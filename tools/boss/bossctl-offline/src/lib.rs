//! Offline diagnostics for Boss, independent of the running engine.
use anyhow::{Context, Result, bail};
use boss_dispatch_events::DispatchEvent;
use boss_dispatch_reader as dispatch_reader;
use boss_work_db::WorkDb;
use bossctl_offline_args::*;
use clap::Parser;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};
mod dispatch_stats;
mod doctor;
mod doctor_spawn;
mod enrollment;
mod focus_diagnosis;
mod logs;
mod pause_history;
mod progression;
mod stream_integrity;
mod ui_stalls_summary;

pub fn run() -> ExitCode {
    let cli = OfflineCli::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("bossctl: failed to start tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };
    match runtime.block_on(dispatch(cli)) {
        Ok(()) => stream_integrity::exit_code(),
        Err(err) => {
            eprintln!("bossctl: {err:#}");
            ExitCode::from(1)
        }
    }
}

async fn dispatch(cli: OfflineCli) -> Result<()> {
    let json = cli.global.json;
    match cli.command {
        OfflineCommand::Doctor {
            action: DoctorAction::Tmux,
        } => doctor::run_tmux_preflight(json).await,
        OfflineCommand::Enrollment { action } => enrollment::run(json, action),
        OfflineCommand::Dispatch { action } => match action {
            OfflineDispatchAction::Tail(TailArgs {
                state_root,
                n,
                stage,
                outcome,
            }) => dispatch_tail(json, state_root, n, stage, outcome),
            OfflineDispatchAction::Diagnose(DiagnoseArgs {
                id,
                state_root,
                signatures_only,
            }) => dispatch_diagnose(json, state_root, &id, signatures_only),
            OfflineDispatchAction::GhostActive(GhostActiveArgs {
                state_root,
                stalled_after_secs,
                include_stalled,
            }) => dispatch_ghost_active(json, state_root, stalled_after_secs, include_stalled),
            OfflineDispatchAction::Stats(StatsArgs { state_root, since, top }) => {
                dispatch_stats::dispatch_stats(json, state_root, since.as_deref(), top)
            }
            OfflineDispatchAction::State(StateArgs {
                history: true,
                n,
                state_root,
            }) => pause_history::dispatch_pause_history(json, state_root, n),
            OfflineDispatchAction::State(_) => {
                bail!("live dispatch state requires bossctl; use --history for offline inspection")
            }
        },
        OfflineCommand::Logs(LogsArgs {
            source,
            tail,
            follow,
            grep,
            since,
            until,
            target,
            level,
            fields,
            execution_id,
            state_root,
            summary,
        }) => {
            let query = logs::LogsQuery {
                tail,
                grep,
                since,
                until,
                target,
                level,
                fields,
                execution_id,
            };
            if summary {
                logs::logs_summary(json, source, state_root, query)
            } else if follow {
                logs::logs_follow(source, state_root, query).await
            } else {
                logs::logs_tail(json, source, state_root, query)
            }
        }
    }
}

pub(crate) fn resolve_state_root(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    dispatch_reader::default_state_root().ok_or_else(|| {
        anyhow::anyhow!("cannot resolve Boss state root: HOME is unset and no --state-root was provided")
    })
}

fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn dispatch_tail(
    json: bool,
    state_root: Option<PathBuf>,
    n: usize,
    stage_filter: Option<String>,
    outcome_filter: Option<String>,
) -> Result<()> {
    let root = resolve_state_root(state_root)?;
    let read = dispatch_reader::read_current(&root)?;
    let integrity = stream_integrity::IntegrityReport::new(read.damage);
    let events = read.events;
    let slice = filter_and_tail(&events, n, stage_filter.as_deref(), outcome_filter.as_deref());

    if json {
        println!(
            "{}",
            serde_json::json!({
                "events": build_tail_json(slice),
                "stream_integrity": integrity.to_json(),
            })
        );
    } else {
        integrity.print_notice();
        if slice.is_empty() {
            println!("no dispatch events");
        } else {
            for event in slice {
                print_dispatch_event_short(event);
            }
        }
    }
    Ok(())
}

fn dispatch_diagnose(json: bool, state_root: Option<PathBuf>, id: &str, signatures_only: bool) -> Result<()> {
    let root = resolve_state_root(state_root.clone())?;
    // Optional state.db: resolve work-item ↔ executions and SIG-2 facts.
    // Missing/unreadable db is non-fatal for the file-scan path — but a
    // friendly short-id selector *must* resolve via the shared WorkDb
    // choke point. Passing a short id through as a literal yields a
    // confident empty "no dispatch events" answer that misdiagnoses a
    // live work item as never dispatched.
    let db = open_state_db(state_root).ok();
    let id = resolve_diagnose_id(db.as_ref(), id)?;
    doctor::run_diagnose(&root, &id, json, signatures_only, now_epoch_ms(), db.as_ref())
}

/// Shared id-resolution choke point for `dispatch diagnose`.
///
/// Friendly short-id forms (`T-form`, `#n`, bare `n`, `slug/n`) go
/// through [`WorkDb::resolve_work_item_ref`]. Unresolvable / ambiguous
/// short ids are hard errors (non-zero exit, explicit message) — never
/// an empty diagnose result. Opaque forms (execution ids, primary ids)
/// pass through for the existing file-scan / db execution lookup.
fn resolve_diagnose_id(db: Option<&boss_work_db::WorkDb>, id: &str) -> Result<String> {
    if !boss_protocol::is_friendly_work_item_selector(id) {
        return Ok(id.to_owned());
    }
    let Some(work_db) = db else {
        anyhow::bail!(
            "could not resolve id {id}: state.db unavailable \
             (pass --state-root, or use a primary task_… / exec_… id)"
        );
    };
    work_db
        .resolve_work_item_ref(id)
        .map_err(|err| anyhow::anyhow!("{err}"))
}

fn dispatch_ghost_active(
    json: bool,
    state_root: Option<PathBuf>,
    stalled_after_secs: u64,
    include_stalled: bool,
) -> Result<()> {
    let root = resolve_state_root(state_root.clone())?;
    let now = now_epoch_ms();
    let threshold_ms = (stalled_after_secs as u128).saturating_mul(1000);
    let report = dispatch_reader::ghost_active(&root, now, threshold_ms)?;
    // Every entry here is an absence claim ("never reached a terminal stage"),
    // so the integrity of the mirrors it was derived from is part of the answer.
    let integrity = stream_integrity::IntegrityReport::new(report.damage);
    // The reader crate is file-scan-only. A completed work item (or a
    // closed comment) can still have a non-terminal dispatch timeline
    // — comment executions often never reach `pane_spawned ok` — so
    // those rows are not ghost-active regardless of the last event.
    // Missing / unreadable `state.db` is non-fatal: keep the
    // event-shape list rather than failing the command, but surface
    // that the closed-work-item filter did not run (help text promises
    // it, so a silent skip would be an unannounced weaker answer).
    let db_result = open_state_db(state_root);
    let work_item_filter = work_item_filter_status(&db_result);
    let mut entries = drop_closed_work_items(report.entries, db_result.as_ref().ok());
    if include_stalled {
        entries.retain(|e| e.stalled);
    }

    if json {
        println!("{}", ghost_active_json_payload(&entries, &integrity, work_item_filter));
        return Ok(());
    }
    integrity.print_notice();
    if let Err(err) = &db_result {
        eprintln!("{}", work_item_filter_unavailable_notice(err));
    }
    if entries.is_empty() {
        println!("no ghost-active executions");
    } else {
        for entry in &entries {
            let elapsed_s = entry.elapsed_since_last_ms / 1000;
            let stalled_tag = if entry.stalled { "  [stalled]" } else { "" };
            let work_item = entry.work_item_id.as_deref().unwrap_or("-");
            println!(
                "{}  last={}/{}  elapsed={}s  work_item={}{}",
                entry.execution_id, entry.last_stage, entry.last_outcome, elapsed_s, work_item, stalled_tag,
            );
        }
    }
    Ok(())
}

/// `"applied"` when `state.db` opened and the closed-work-item filter
/// ran; `"skipped: state.db unavailable"` when it did not, so a
/// `--json` consumer can tell a filtered list from an unfiltered one.
fn work_item_filter_status<T, E>(db: &Result<T, E>) -> &'static str {
    match db {
        Ok(_) => "applied",
        Err(_) => "skipped: state.db unavailable",
    }
}

fn work_item_filter_unavailable_notice(err: &impl std::fmt::Display) -> String {
    format!("note: state.db unavailable ({err:#}); closed work items were not filtered out")
}

fn ghost_active_json_payload(
    entries: &[dispatch_reader::GhostActiveEntry],
    integrity: &stream_integrity::IntegrityReport,
    work_item_filter: &str,
) -> serde_json::Value {
    serde_json::json!({
        "ghost_active": entries,
        "stream_integrity": integrity.to_json(),
        "work_item_filter": work_item_filter,
    })
}

/// Drop ghost-active entries whose bound work item (or comment) is already
/// closed. The reader crate stays file-scan-only; this is the CLI-layer
/// counterpart of "a terminal work-item status is not ghost-active
/// regardless of the last event".
///
/// Entries with no `work_item_id`, an unknown/unreadable id, or a row
/// that cannot be loaded are kept: those are still event-shape ghost
/// timelines, and dropping them would hide the rows this listing exists
/// to surface. When `db` is `None` (state.db missing), every entry is
/// kept — callers must surface that skip (human notice / `--json`
/// `work_item_filter`) rather than emitting an unannounced weaker list.
fn drop_closed_work_items(
    entries: Vec<dispatch_reader::GhostActiveEntry>,
    db: Option<&WorkDb>,
) -> Vec<dispatch_reader::GhostActiveEntry> {
    let Some(db) = db else {
        return entries;
    };
    entries
        .into_iter()
        .filter(|entry| {
            let Some(id) = entry.work_item_id.as_deref() else {
                return true;
            };
            match db.is_bound_work_item_closed(id) {
                Ok(closed) => !closed,
                Err(_) => true,
            }
        })
        .collect()
}

fn filter_and_tail<'a>(
    events: &'a [DispatchEvent],
    n: usize,
    stage: Option<&str>,
    outcome: Option<&str>,
) -> Vec<&'a DispatchEvent> {
    let mut filtered: Vec<&DispatchEvent> = events
        .iter()
        .filter(|e| stage.is_none_or(|s| e.stage == s))
        .filter(|e| outcome.is_none_or(|o| e.outcome == o))
        .collect();
    let total = filtered.len();
    let start = total.saturating_sub(n);
    filtered.drain(..start);
    filtered
}

fn build_tail_json(slice: Vec<&DispatchEvent>) -> serde_json::Value {
    let events: Vec<&DispatchEvent> = slice;
    serde_json::json!({
        "events": events,
    })
}

fn print_dispatch_event_short(event: &DispatchEvent) {
    let worker = event.worker_id.as_deref().unwrap_or("-");
    let err = event.error_message.as_deref().unwrap_or("");
    if err.is_empty() {
        println!(
            "{}  {}/{}  exec={}  worker={}",
            event.ts_epoch_ms, event.stage, event.outcome, event.execution_id, worker,
        );
    } else {
        println!(
            "{}  {}/{}  exec={}  worker={}  error={}",
            event.ts_epoch_ms, event.stage, event.outcome, event.execution_id, worker, err,
        );
    }
}

pub(crate) fn resolve_db_path(state_root: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(root) = state_root {
        return Ok(root.join("state.db"));
    }
    if let Some(path) = std::env::var_os("BOSS_DB_PATH") {
        return Ok(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("cannot resolve Boss state.db: HOME is unset; pass --state-root"))?;
    Ok(PathBuf::from(home).join("Library/Application Support/Boss/state.db"))
}

/// Inspect existing state without migrations or writes.
fn open_state_db(state_root: Option<PathBuf>) -> Result<WorkDb> {
    // `reader()` keeps the connection read-only but swaps the short inspection
    // busy timeout for the shared one, so checkpoints and WAL recovery are
    // waited out.
    WorkDb::open_read_only(resolve_db_path(state_root)?)
        .and_then(|db| db.reader())
        .context("opening state.db")
}

#[cfg(test)]
mod tests;
