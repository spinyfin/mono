//! Per-version responsiveness summary for `bossctl logs ui-stalls --summary`.
//!
//! Reads day-rotated `ui-stalls-YYYY-MM-DD.jsonl` lines (both `"kind": "minute"`
//! summaries and `"kind": "stall"` freeze lines, plus legacy stall lines that
//! omit `"kind"`), deduplicates multi-line stall episodes by `id` (keeping the
//! longest observed duration and resolved status if any line resolved), and
//! groups metrics by `app_version` so two releases can be compared in one
//! command.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Default)]
struct EpisodeAgg {
    app_version: String,
    duration_ms: f64,
    ongoing: bool,
    screen: String,
    ts_epoch_ms: i64,
}

#[derive(Debug, Default, bon::Builder)]
struct VersionBucket {
    first_ts_ms: Option<i64>,
    last_ts_ms: Option<i64>,
    minutes: usize,
    window_seconds_total: f64,
    cpu_pct_sum: f64,
    cpu_pct_count: usize,
    cpu_pct_max: f64,
    load_sum: f64,
    load_count: usize,
    load_max: f64,
    max_chat_items: u64,
    max_mounted_chat_rows: u64,
    max_agents: u64,
    max_tasks: u64,
    max_open_windows: u64,
    stacks_captured: u64,
    monitor_heartbeat_cpu_ms_sum: f64,
    monitor_heartbeat_window_ms_sum: f64,
    monitor_watchdog_cpu_ms_sum: f64,
    monitor_watchdog_window_ms_sum: f64,
    monitor_heartbeat_max_ms: Option<f64>,
    episodes: Vec<EpisodeAgg>,
    screen_totals: BTreeMap<String, (usize, f64)>,
}

impl VersionBucket {
    fn observe_ts(&mut self, ts: i64) {
        self.first_ts_ms = Some(self.first_ts_ms.map_or(ts, |prev| prev.min(ts)));
        self.last_ts_ms = Some(self.last_ts_ms.map_or(ts, |prev| prev.max(ts)));
    }
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct ScreenSummary {
    pub screen: String,
    pub freezes: usize,
    pub total_ms: f64,
}

#[derive(Debug, Serialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct VersionSummary {
    pub app_version: String,
    pub minutes: usize,
    pub freezes: usize,
    pub ongoing_freezes: usize,
    pub freezes_ge_1s: usize,
    pub freezes_per_hour: Option<f64>,
    pub total_freeze_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub avg_main_cpu_pct: Option<f64>,
    pub max_main_cpu_pct: Option<f64>,
    pub avg_load_1m: Option<f64>,
    pub max_load_1m: Option<f64>,
    pub avg_monitor_heartbeat_cpu_pct: Option<f64>,
    pub avg_monitor_watchdog_cpu_pct: Option<f64>,
    pub avg_monitor_total_cpu_pct: Option<f64>,
    pub max_monitor_heartbeat_ms: Option<f64>,
    pub max_chat_items: u64,
    pub max_mounted_chat_rows: u64,
    pub max_agents: u64,
    pub max_tasks: u64,
    pub max_open_windows: u64,
    pub stacks_captured: u64,
    pub top_screens: Vec<ScreenSummary>,
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct UiStallsSummary {
    pub versions: Vec<VersionSummary>,
    pub unparsed_lines: usize,
}

fn nearest_rank_percentile(sorted: &[f64], pct: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (sorted.len() * pct).saturating_sub(1) / 100;
    sorted[idx.min(sorted.len() - 1)]
}

fn screen_label(v: &Value) -> String {
    let screen = v.get("screen").and_then(Value::as_str).filter(|s| !s.is_empty());
    let panel = v.get("panel").and_then(Value::as_str).filter(|s| !s.is_empty());
    match (screen, panel) {
        (Some(s), Some(p)) if s != p => format!("{s} · {p}"),
        (Some(s), _) => s.to_owned(),
        (None, Some(p)) => p.to_owned(),
        (None, None) => v
            .get("context")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_owned(),
    }
}

fn version_of(v: &Value) -> String {
    v.get("app_version")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

pub(crate) fn summarize_lines<I, S>(lines: I) -> UiStallsSummary
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut episodes_by_id: BTreeMap<String, EpisodeAgg> = BTreeMap::new();
    let mut anon_episodes: Vec<EpisodeAgg> = Vec::new();
    let mut buckets: BTreeMap<String, VersionBucket> = BTreeMap::new();
    let mut unparsed_lines = 0usize;

    for line in lines {
        let raw = line.as_ref().trim();
        if raw.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            unparsed_lines += 1;
            continue;
        };

        let kind = v.get("kind").and_then(Value::as_str).unwrap_or("stall");
        let ts = v.get("ts_epoch_ms").and_then(Value::as_i64).unwrap_or(0);
        let version = version_of(&v);

        if kind == "minute" {
            let bucket = buckets.entry(version).or_default();
            if ts > 0 {
                bucket.observe_ts(ts);
            }
            bucket.minutes += 1;
            if let Some(ws) = v.get("window_seconds").and_then(Value::as_f64)
                && ws > 0.0
            {
                bucket.window_seconds_total += ws;
                let window_ms = ws * 1000.0;
                if let Some(hb_ms) = v.get("monitor_heartbeat_cpu_ms").and_then(Value::as_f64)
                    && hb_ms >= 0.0
                {
                    bucket.monitor_heartbeat_cpu_ms_sum += hb_ms;
                    bucket.monitor_heartbeat_window_ms_sum += window_ms;
                }
                if let Some(wd_ms) = v.get("monitor_watchdog_cpu_ms").and_then(Value::as_f64)
                    && wd_ms >= 0.0
                {
                    bucket.monitor_watchdog_cpu_ms_sum += wd_ms;
                    bucket.monitor_watchdog_window_ms_sum += window_ms;
                }
            }
            if let Some(hb_max) = v.get("monitor_heartbeat_max_ms").and_then(Value::as_f64)
                && hb_max >= 0.0
            {
                bucket.monitor_heartbeat_max_ms =
                    Some(bucket.monitor_heartbeat_max_ms.map_or(hb_max, |prev| prev.max(hb_max)));
            }
            if let Some(cpu) = v.get("main_cpu_pct").and_then(Value::as_f64)
                && cpu >= 0.0
            {
                bucket.cpu_pct_sum += cpu;
                bucket.cpu_pct_count += 1;
                bucket.cpu_pct_max = bucket.cpu_pct_max.max(cpu);
            }
            if let Some(load) = v.get("load_avg_1m").and_then(Value::as_f64)
                && load >= 0.0
            {
                bucket.load_sum += load;
                bucket.load_count += 1;
                bucket.load_max = bucket.load_max.max(load);
            }
            if let Some(n) = v.get("chat_items").and_then(Value::as_u64) {
                bucket.max_chat_items = bucket.max_chat_items.max(n);
            }
            if let Some(n) = v.get("mounted_chat_rows").and_then(Value::as_u64) {
                bucket.max_mounted_chat_rows = bucket.max_mounted_chat_rows.max(n);
            }
            if let Some(n) = v.get("agents").and_then(Value::as_u64) {
                bucket.max_agents = bucket.max_agents.max(n);
            }
            if let Some(n) = v.get("tasks").and_then(Value::as_u64) {
                bucket.max_tasks = bucket.max_tasks.max(n);
            }
            if let Some(n) = v.get("open_windows").and_then(Value::as_u64) {
                bucket.max_open_windows = bucket.max_open_windows.max(n);
            }
            if let Some(n) = v.get("stacks_captured").and_then(Value::as_u64) {
                bucket.stacks_captured += n;
            }
            continue;
        }

        // Stall record (explicit "kind": "stall" or legacy record without kind).
        let Some(duration_ms) = v.get("duration_ms").and_then(Value::as_f64) else {
            unparsed_lines += 1;
            continue;
        };
        let ongoing = match (
            v.get("ongoing").and_then(Value::as_bool),
            v.get("phase").and_then(Value::as_str),
        ) {
            (Some(flag), _) => flag,
            (None, Some("ongoing")) => true,
            _ => false,
        };
        let screen = screen_label(&v);
        let id = v.get("id").and_then(Value::as_str).map(str::to_owned);

        let bucket = buckets.entry(version.clone()).or_default();
        if let Some(n) = v.get("chat_items").and_then(Value::as_u64) {
            bucket.max_chat_items = bucket.max_chat_items.max(n);
        }
        if let Some(n) = v.get("mounted_chat_rows").and_then(Value::as_u64) {
            bucket.max_mounted_chat_rows = bucket.max_mounted_chat_rows.max(n);
        }
        if let Some(n) = v.get("agents").and_then(Value::as_u64) {
            bucket.max_agents = bucket.max_agents.max(n);
        }
        if let Some(n) = v.get("tasks").and_then(Value::as_u64) {
            bucket.max_tasks = bucket.max_tasks.max(n);
        }
        if let Some(n) = v.get("open_windows").and_then(Value::as_u64) {
            bucket.max_open_windows = bucket.max_open_windows.max(n);
        }
        if ts > 0 {
            bucket.observe_ts(ts);
        }

        if let Some(id) = id {
            episodes_by_id
                .entry(id)
                .and_modify(|ep| {
                    if duration_ms >= ep.duration_ms {
                        ep.duration_ms = duration_ms;
                        if !screen.is_empty() && screen != "unknown" {
                            ep.screen = screen.clone();
                        }
                    }
                    if ep.app_version == "unknown" && version != "unknown" {
                        ep.app_version = version.clone();
                    }
                    ep.ongoing = ep.ongoing && ongoing;
                    if ts > 0 && (ep.ts_epoch_ms == 0 || ts < ep.ts_epoch_ms) {
                        ep.ts_epoch_ms = ts;
                    }
                })
                .or_insert(EpisodeAgg {
                    app_version: version,
                    duration_ms,
                    ongoing,
                    screen,
                    ts_epoch_ms: ts,
                });
        } else {
            anon_episodes.push(EpisodeAgg {
                app_version: version,
                duration_ms,
                ongoing,
                screen,
                ts_epoch_ms: ts,
            });
        }
    }

    for ep in episodes_by_id.into_values().chain(anon_episodes) {
        let bucket = buckets.entry(ep.app_version.clone()).or_default();
        if ep.ts_epoch_ms > 0 {
            bucket.observe_ts(ep.ts_epoch_ms);
        }
        let entry = bucket.screen_totals.entry(ep.screen.clone()).or_insert((0, 0.0));
        entry.0 += 1;
        entry.1 += ep.duration_ms;
        bucket.episodes.push(ep);
    }

    let mut ordered: Vec<(String, VersionBucket)> = buckets.into_iter().collect();
    ordered.sort_by_key(|(version, b)| (b.first_ts_ms.unwrap_or(i64::MAX), version.clone()));

    let versions = ordered
        .into_iter()
        .map(|(app_version, b)| {
            let mut durations: Vec<f64> = b.episodes.iter().map(|e| e.duration_ms).collect();
            durations.sort_by(f64::total_cmp);
            let freezes = b.episodes.len();
            let ongoing_freezes = b.episodes.iter().filter(|e| e.ongoing).count();
            let freezes_ge_1s = durations.iter().filter(|&&d| d >= 1000.0).count();
            let total_freeze_ms: f64 = durations.iter().sum();
            let max_ms = durations.last().copied().unwrap_or(0.0);
            let hours = if b.window_seconds_total > 0.0 {
                Some(b.window_seconds_total / 3600.0)
            } else if b.minutes > 0 {
                Some(b.minutes as f64 / 60.0)
            } else if let (Some(first), Some(last)) = (b.first_ts_ms, b.last_ts_ms)
                && last > first
            {
                Some((last - first) as f64 / 3_600_000.0)
            } else {
                None
            };
            let freezes_per_hour = hours.filter(|&h| h > 0.0).map(|h| freezes as f64 / h);

            let mut top_screens: Vec<ScreenSummary> = b
                .screen_totals
                .into_iter()
                .map(|(screen, (count, total_ms))| ScreenSummary {
                    screen,
                    freezes: count,
                    total_ms,
                })
                .collect();
            top_screens.sort_by(|a, b| b.total_ms.total_cmp(&a.total_ms).then_with(|| a.screen.cmp(&b.screen)));
            top_screens.truncate(3);

            VersionSummary {
                app_version,
                minutes: b.minutes,
                freezes,
                ongoing_freezes,
                freezes_ge_1s,
                freezes_per_hour,
                total_freeze_ms,
                p50_ms: nearest_rank_percentile(&durations, 50),
                p95_ms: nearest_rank_percentile(&durations, 95),
                max_ms,
                avg_main_cpu_pct: (b.cpu_pct_count > 0).then(|| b.cpu_pct_sum / b.cpu_pct_count as f64),
                max_main_cpu_pct: (b.cpu_pct_count > 0).then_some(b.cpu_pct_max),
                avg_load_1m: (b.load_count > 0).then(|| b.load_sum / b.load_count as f64),
                max_load_1m: (b.load_count > 0).then_some(b.load_max),
                avg_monitor_heartbeat_cpu_pct: (b.monitor_heartbeat_window_ms_sum > 0.0)
                    .then(|| (b.monitor_heartbeat_cpu_ms_sum / b.monitor_heartbeat_window_ms_sum) * 100.0),
                avg_monitor_watchdog_cpu_pct: (b.monitor_watchdog_window_ms_sum > 0.0)
                    .then(|| (b.monitor_watchdog_cpu_ms_sum / b.monitor_watchdog_window_ms_sum) * 100.0),
                avg_monitor_total_cpu_pct: (b.monitor_heartbeat_window_ms_sum > 0.0
                    && b.monitor_watchdog_window_ms_sum > 0.0)
                    .then(|| {
                        let hb = (b.monitor_heartbeat_cpu_ms_sum / b.monitor_heartbeat_window_ms_sum) * 100.0;
                        let wd = (b.monitor_watchdog_cpu_ms_sum / b.monitor_watchdog_window_ms_sum) * 100.0;
                        hb + wd
                    }),
                max_monitor_heartbeat_ms: b.monitor_heartbeat_max_ms,
                max_chat_items: b.max_chat_items,
                max_mounted_chat_rows: b.max_mounted_chat_rows,
                max_agents: b.max_agents,
                max_tasks: b.max_tasks,
                max_open_windows: b.max_open_windows,
                stacks_captured: b.stacks_captured,
                top_screens,
            }
        })
        .collect();

    UiStallsSummary {
        versions,
        unparsed_lines,
    }
}

pub(crate) fn render_text(summary: &UiStallsSummary) -> String {
    if summary.versions.is_empty() {
        return "No ui-stalls records matched.\n".to_owned();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:<22} {:>5} {:>7} {:>7} {:>6} {:>7} {:>9} {:>7} {:>7} {:>7} {:>7} {:>6}\n",
        "VERSION",
        "MIN",
        "FREEZES",
        "ONGOING",
        ">=1s",
        "FRZ/HR",
        "TOTAL_MS",
        "P50_MS",
        "P95_MS",
        "MAX_MS",
        "CPU%",
        "LOAD"
    ));
    for v in &summary.versions {
        let rate = v
            .freezes_per_hour
            .map(|r| format!("{r:.1}"))
            .unwrap_or_else(|| "-".to_owned());
        let cpu = v
            .avg_main_cpu_pct
            .map(|c| format!("{c:.1}"))
            .unwrap_or_else(|| "-".to_owned());
        let load = v
            .avg_load_1m
            .map(|l| format!("{l:.2}"))
            .unwrap_or_else(|| "-".to_owned());
        out.push_str(&format!(
            "{:<22} {:>5} {:>7} {:>7} {:>6} {:>7} {:>9.0} {:>7.0} {:>7.0} {:>7.0} {:>7} {:>6}\n",
            v.app_version,
            v.minutes,
            v.freezes,
            v.ongoing_freezes,
            v.freezes_ge_1s,
            rate,
            v.total_freeze_ms,
            v.p50_ms,
            v.p95_ms,
            v.max_ms,
            cpu,
            load
        ));
        if !v.top_screens.is_empty() {
            let screens: Vec<String> = v
                .top_screens
                .iter()
                .map(|s| format!("{} ({}, {:.0} ms)", s.screen, s.freezes, s.total_ms))
                .collect();
            out.push_str(&format!("  top screens: {}\n", screens.join("; ")));
        }
        if v.minutes > 0 {
            let hb = v
                .avg_monitor_heartbeat_cpu_pct
                .map(|p| format!("{p:.3}%"))
                .unwrap_or_else(|| "unknown".to_owned());
            let wd = v
                .avg_monitor_watchdog_cpu_pct
                .map(|p| format!("{p:.3}%"))
                .unwrap_or_else(|| "unknown".to_owned());
            let total = v
                .avg_monitor_total_cpu_pct
                .map(|p| format!("{p:.3}%"))
                .unwrap_or_else(|| "unknown".to_owned());
            let hb_max = v
                .max_monitor_heartbeat_ms
                .map(|ms| format!("{ms:.2} ms"))
                .unwrap_or_else(|| "unknown".to_owned());
            out.push_str(&format!(
                "  monitor: hb={hb} wd+log={wd} total={total} hb_max={hb_max}\n"
            ));
        }
        if v.max_chat_items > 0 || v.max_agents > 0 || v.max_tasks > 0 || v.stacks_captured > 0 {
            out.push_str(&format!(
                "  peak: windows={} chat_items={} mounted_rows={} agents={} tasks={} stacks={}\n",
                v.max_open_windows,
                v.max_chat_items,
                v.max_mounted_chat_rows,
                v.max_agents,
                v.max_tasks,
                v.stacks_captured
            ));
        }
    }
    if summary.unparsed_lines > 0 {
        out.push_str(&format!("note: skipped {} unparsed line(s)\n", summary.unparsed_lines));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_episodes_and_compares_two_versions() {
        let lines = vec![
            // Version 1.0.0: 2 minutes, 1 resolved freeze (initial 260ms, final 1750ms) + 1 ongoing freeze (900ms)
            r#"{"kind":"minute","ts_epoch_ms":1000,"app_version":"1.0.0","window_seconds":60,"main_cpu_pct":12.0,"load_avg_1m":3.5,"chat_items":400,"mounted_chat_rows":24,"agents":4,"tasks":30,"open_windows":2,"stacks_captured":1}"#,
            r#"{"kind":"minute","ts_epoch_ms":61000,"app_version":"1.0.0","window_seconds":60,"main_cpu_pct":18.0,"load_avg_1m":4.5,"chat_items":500,"mounted_chat_rows":30,"agents":5,"tasks":35,"open_windows":3,"stacks_captured":0}"#,
            r#"{"kind":"stall","id":"ep-1","ts_epoch_ms":10000,"app_version":"1.0.0","duration_ms":260,"ongoing":true,"phase":"ongoing","screen":"work/kanban","panel":"coordinator-chat"}"#,
            r#"{"kind":"stall","id":"ep-1","ts_epoch_ms":10000,"app_version":"1.0.0","duration_ms":1750,"ongoing":false,"phase":"resolved","screen":"work/kanban","panel":"coordinator-chat"}"#,
            r#"{"kind":"stall","id":"ep-2","ts_epoch_ms":70000,"app_version":"1.0.0","duration_ms":900,"ongoing":true,"phase":"ongoing","screen":"agents","panel":"terminals"}"#,
            // Version 1.1.0: 1 minute, 1 small resolved freeze (310ms)
            r#"{"kind":"minute","ts_epoch_ms":121000,"app_version":"1.1.0","window_seconds":60,"main_cpu_pct":6.0,"load_avg_1m":2.0,"chat_items":500,"mounted_chat_rows":22,"agents":5,"tasks":35,"open_windows":2,"stacks_captured":0}"#,
            r#"{"kind":"stall","id":"ep-3","ts_epoch_ms":130000,"app_version":"1.1.0","duration_ms":310,"ongoing":false,"phase":"resolved","screen":"work/kanban","panel":"kanban"}"#,
        ];

        let summary = summarize_lines(lines);
        assert_eq!(summary.unparsed_lines, 0);
        assert_eq!(summary.versions.len(), 2);

        let v1 = &summary.versions[0];
        assert_eq!(v1.app_version, "1.0.0");
        assert_eq!(v1.minutes, 2);
        assert_eq!(v1.freezes, 2);
        assert_eq!(v1.ongoing_freezes, 1);
        assert_eq!(v1.freezes_ge_1s, 1);
        assert_eq!(v1.total_freeze_ms, 2650.0);
        assert_eq!(v1.max_ms, 1750.0);
        assert_eq!(v1.avg_main_cpu_pct, Some(15.0));
        assert_eq!(v1.avg_load_1m, Some(4.0));
        assert_eq!(v1.max_chat_items, 500);
        assert_eq!(v1.max_mounted_chat_rows, 30);
        assert_eq!(v1.stacks_captured, 1);
        assert_eq!(v1.top_screens[0].screen, "work/kanban · coordinator-chat");

        let v2 = &summary.versions[1];
        assert_eq!(v2.app_version, "1.1.0");
        assert_eq!(v2.freezes, 1);
        assert_eq!(v2.ongoing_freezes, 0);
        assert_eq!(v2.max_ms, 310.0);

        let text = render_text(&summary);
        assert!(text.contains("FRZ/HR"));
        assert!(text.contains("1.0.0"));
        assert!(text.contains("1.1.0"));
        assert!(text.contains("60.0"));
        assert!(text.contains("1750"));
        assert!(text.contains("work/kanban · coordinator-chat"));
    }

    #[test]
    fn render_text_shows_dash_when_freezes_per_hour_is_none() {
        let lines = vec![r#"{"id":"single-1","ts_epoch_ms":1000,"duration_ms":346,"context":"Boss"}"#];
        let summary = summarize_lines(lines);
        assert_eq!(summary.versions[0].freezes_per_hour, None);
        let text = render_text(&summary);
        assert!(text.contains("FRZ/HR"));
        assert!(text.contains(" - "));
    }

    #[test]
    fn legacy_records_without_kind_or_version_group_under_unknown() {
        let lines = vec![
            r#"{"id":"legacy-1","ts_epoch_ms":1000,"duration_ms":346,"context":"Boss"}"#,
            "not valid json",
        ];
        let summary = summarize_lines(lines);
        assert_eq!(summary.unparsed_lines, 1);
        assert_eq!(summary.versions.len(), 1);
        let v = &summary.versions[0];
        assert_eq!(v.app_version, "unknown");
        assert_eq!(v.freezes, 1);
        assert_eq!(v.ongoing_freezes, 0);
        assert_eq!(v.max_ms, 346.0);
        assert_eq!(v.avg_monitor_heartbeat_cpu_pct, None);
        assert_eq!(v.avg_monitor_watchdog_cpu_pct, None);
        assert_eq!(v.avg_monitor_total_cpu_pct, None);
        assert_eq!(v.max_monitor_heartbeat_ms, None);
        assert_eq!(v.top_screens[0].screen, "Boss");
    }

    #[test]
    fn monitor_cost_aggregates_per_version_and_legacy_minutes_show_unknown() {
        let lines = vec![
            // New version with monitor cost fields across two 60s windows.
            r#"{"kind":"minute","ts_epoch_ms":1000,"app_version":"2.0.0","window_seconds":60,"monitor_heartbeat_cpu_ms":30,"monitor_watchdog_cpu_ms":60,"monitor_heartbeat_max_ms":0.42}"#,
            r#"{"kind":"minute","ts_epoch_ms":61000,"app_version":"2.0.0","window_seconds":60,"monitor_heartbeat_cpu_ms":90,"monitor_watchdog_cpu_ms":180,"monitor_heartbeat_max_ms":1.25}"#,
            // Older version whose minute records omit monitor cost fields.
            r#"{"kind":"minute","ts_epoch_ms":121000,"app_version":"1.9.0","window_seconds":60,"main_cpu_pct":8.0}"#,
        ];
        let summary = summarize_lines(lines);
        assert_eq!(summary.versions.len(), 2);

        let v2 = &summary.versions[0];
        assert_eq!(v2.app_version, "2.0.0");
        // (30 + 90) / 120_000 * 100 = 0.1%
        assert!((v2.avg_monitor_heartbeat_cpu_pct.unwrap() - 0.1).abs() < 1e-9);
        // (60 + 180) / 120_000 * 100 = 0.2%
        assert!((v2.avg_monitor_watchdog_cpu_pct.unwrap() - 0.2).abs() < 1e-9);
        assert!((v2.avg_monitor_total_cpu_pct.unwrap() - 0.3).abs() < 1e-9);
        assert!((v2.max_monitor_heartbeat_ms.unwrap() - 1.25).abs() < 1e-9);

        let v1 = &summary.versions[1];
        assert_eq!(v1.app_version, "1.9.0");
        assert_eq!(v1.avg_monitor_heartbeat_cpu_pct, None);
        assert_eq!(v1.avg_monitor_watchdog_cpu_pct, None);
        assert_eq!(v1.avg_monitor_total_cpu_pct, None);
        assert_eq!(v1.max_monitor_heartbeat_ms, None);

        let text = render_text(&summary);
        assert!(
            text.contains("monitor: hb=0.100% wd+log=0.200% total=0.300% hb_max=1.25 ms"),
            "{text}"
        );
        assert!(
            text.contains("monitor: hb=unknown wd+log=unknown total=unknown hb_max=unknown"),
            "{text}"
        );
    }
}
