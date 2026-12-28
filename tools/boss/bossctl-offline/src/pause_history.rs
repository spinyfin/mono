//! Offline dispatch pause/resume audit history.
use crate::resolve_state_root;
use anyhow::Result;
use boss_dispatch_events::DispatchEvent;
use boss_dispatch_reader as dispatch_reader;
use std::path::PathBuf;

/// Print recent dispatch pause/resume episodes with their full audit
/// evidence — file-scan only over `dispatch-events/current.jsonl` (same
/// pattern as `dispatch tail`/`diagnose`), so it works even when the engine
/// is wedged and doesn't depend on the live RPC state `dispatch state`
/// reads. Surfaces both operator (`dispatch_paused`/`dispatch_resumed`,
/// `origin: "operator"`) and breaker-originated (`origin: "breaker"`,
/// carrying the full `trigger` evidence — which executions/work
/// items/slots failed to spawn, over what window, against which
/// threshold) episodes in one place.
pub(super) fn dispatch_pause_history(json: bool, state_root: Option<PathBuf>, n: usize) -> Result<()> {
    let root = resolve_state_root(state_root)?;
    let read = dispatch_reader::read_current(&root)?;
    // A pause episode is read as a pair; an unreadable record can hide the
    // `dispatch_resumed` half and make a closed episode look open.
    let integrity = crate::stream_integrity::IntegrityReport::new(read.damage);
    let events = read.events;
    let mut episodes: Vec<&DispatchEvent> = events
        .iter()
        .filter(|e| e.stage == "dispatch_paused" || e.stage == "dispatch_resumed")
        .collect();
    episodes.reverse();
    episodes.truncate(n);

    if json {
        let value: Vec<serde_json::Value> = episodes
            .iter()
            .map(|e| {
                serde_json::json!({
                    "ts_epoch_ms": e.ts_epoch_ms,
                    "stage": e.stage,
                    "execution_id": e.execution_id,
                    "work_item_id": e.work_item_id,
                    "details": e.details,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "episodes": value,
                "stream_integrity": integrity.to_json(),
            })
        );
        return Ok(());
    }
    integrity.print_notice();

    if episodes.is_empty() {
        println!("no pause/resume episodes recorded");
        return Ok(());
    }

    for event in episodes {
        let kind = if event.stage == "dispatch_paused" {
            "PAUSED"
        } else {
            "RESUMED"
        };
        let origin = event.details["origin"].as_str().unwrap_or("unknown");
        let actor = event.details["actor"].as_str().unwrap_or("unknown");
        println!(
            "{kind}  ts_epoch_ms={} origin={origin} actor={actor}",
            event.ts_epoch_ms
        );
        if let Some(reason) = event.details["reason"].as_str() {
            println!("  reason: {reason}");
        }
        if let Some(scope) = event.details["scope"].as_array() {
            let scope: Vec<&str> = scope.iter().filter_map(|v| v.as_str()).collect();
            println!("  scope: {}", scope.join(","));
        }
        if let Some(duration) = event.details["pause_duration_secs"].as_u64() {
            println!("  pause_duration_secs: {duration}");
        }
        let trigger = &event.details["trigger"];
        if !trigger.is_null() {
            println!("  trigger rule: {}", trigger["rule"].as_str().unwrap_or(""));
            if let Some(triggering) = trigger["triggering_events"].as_array() {
                println!("  triggering events ({}):", triggering.len());
                for ev in triggering {
                    println!(
                        "    execution_id={} work_item_id={} slot_id={} shell_pid={} epoch_secs={}",
                        ev["execution_id"].as_str().unwrap_or(""),
                        ev["work_item_id"].as_str().unwrap_or(""),
                        ev["slot_id"].as_str().unwrap_or(""),
                        ev["shell_pid"].as_i64().unwrap_or(0),
                        ev["epoch_secs"].as_i64().unwrap_or(0),
                    );
                }
            }
        }
    }
    Ok(())
}
