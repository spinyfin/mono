//! Peak context, compactions, inbound turns and experiment arms on coordinator
//! usage slices.
//!
//! The recorded transcript is `run_cost/testdata/coordinator_session.jsonl`:
//! two UTC hours of one coordinator session with a streamed message, a
//! sidechain record, a repeated peer message, a task notification, a repeated
//! compaction record and a second compaction.

use super::tests::{live_record, setup_projects_dir};
use super::*;
use boss_protocol::COORDINATOR_USAGE_KIND;
use boss_usage_report::UsageRunRecord;
use std::io::Write;
use tempfile::TempDir;

const SESSION: &str = include_str!("run_cost/testdata/coordinator_session.jsonl");
const COMPACTED_WORKER_RUN: &str = include_str!("run_cost/testdata/claude_compacted.jsonl");

// 2026-11-25T10:00:00Z and 11:00:00Z.
const HOUR_10: i64 = 1_795_600_800;
const HOUR_11: i64 = 1_795_604_400;

fn context(working_dir: &Path, claude_config: &Path) -> CoordinatorUsageContext {
    CoordinatorUsageContext::builder()
        .working_directory(working_dir.to_owned())
        .claude_config_dir(claude_config.to_owned())
        .live_record(live_record("tok-context", "opus", 1_795_514_000))
        .now_epoch_s(1_795_620_000)
        .build()
}

fn with_launch_arms(mut context: CoordinatorUsageContext, arms: &'static str) -> CoordinatorUsageContext {
    if let Some(record) = context.live_record.as_mut() {
        record.experiment_arms = Some(arms.to_owned());
    }
    context
}

/// The stored coordinator slices as the usage report reads them.
fn coordinator_runs(db: &WorkDb) -> Vec<UsageRunRecord> {
    db.usage_records_for_window(0, i64::MAX)
        .unwrap()
        .runs
        .into_iter()
        .filter(|run| run.execution_kind == COORDINATOR_USAGE_KIND)
        .collect()
}

/// The coordinator's (opus) slice that starts at `hour`.
fn slice_at(records: &[UsageRunRecord], hour: i64) -> &UsageRunRecord {
    let matching: Vec<&UsageRunRecord> = records
        .iter()
        .filter(|r| r.run_created_at_epoch_s == hour && r.run_model.as_deref() == Some("claude-opus-5-5"))
        .collect();
    assert_eq!(matching.len(), 1, "exactly one opus slice for hour {hour}");
    matching[0]
}

fn append_line(path: &Path, line: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

#[tokio::test]
async fn a_compacted_session_reports_peak_context_compactions_and_inbound_turns_per_hour() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    std::fs::write(projects_dir.join("sess-ctx.jsonl"), SESSION).unwrap();

    let ctx = context(&working_dir, &claude_config);
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &ctx)
        .await
        .unwrap();

    let records = coordinator_runs(&db);
    assert_eq!(records.len(), 2, "one slice per hour; events add no slice of their own");
    let ten = slice_at(&records, HOUR_10);
    let eleven = slice_at(&records, HOUR_11);

    // The sidechain record's 900k-token prompt is the subagent's context, not
    // the coordinator's. The peak of hour 10 is msg_b's prompt.
    assert_eq!(ten.peak_context_tokens, Some(1 + 4_000 + 19_800));
    assert_eq!(ten.compactions, Some(0), "a measured zero, not a missing figure");
    assert_eq!(
        ten.inbound_turns,
        Some(1),
        "peer-1 is repeated in the transcript and counts once"
    );
    // Hour 11 holds the largest prompt, both compactions (one repeated record)
    // and the second peer message; the task notification counts nowhere.
    assert_eq!(eleven.peak_context_tokens, Some(1 + 150_000 + 23_800));
    assert_eq!(eleven.compactions, Some(2));
    assert_eq!(eleven.inbound_turns, Some(1));

    // Tokens are untouched by the new figures: msg_a streamed twice (last
    // chunk wins) and the sidechain record is still billed.
    let input: i64 = records.iter().filter_map(|r| r.input_tokens).sum();
    assert_eq!(input, 6 + 1 + 1 + 2 + 1);
}

#[tokio::test]
async fn rereading_after_a_restart_and_appending_keeps_the_figures_exact() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    let transcript = projects_dir.join("sess-ctx.jsonl");
    std::fs::write(&transcript, SESSION).unwrap();
    let ctx = context(&working_dir, &claude_config);

    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &ctx)
        .await
        .unwrap();
    // A fresh recorder has no in-memory state: everything is read again.
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &ctx).await.unwrap();
    let records = coordinator_runs(&db);
    assert_eq!(slice_at(&records, HOUR_11).compactions, Some(2));
    assert_eq!(slice_at(&records, HOUR_11).inbound_turns, Some(1));

    // Later activity in the same hour adds to the counts and raises the peak
    // only when a larger prompt arrives.
    append_line(
        &transcript,
        r#"{"type":"user","uuid":"peer-3","timestamp":"2026-11-25T11:50:00Z","origin":{"kind":"peer"},"message":{"role":"user","content":"ping"}}"#,
    );
    append_line(
        &transcript,
        r#"{"type":"assistant","uuid":"a-6","timestamp":"2026-11-25T11:50:05Z","message":{"id":"msg_e","model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":9000}}}"#,
    );
    recorder.sync(&db, &ctx).await.unwrap();
    let records = coordinator_runs(&db);
    let eleven = slice_at(&records, HOUR_11);
    assert_eq!(eleven.inbound_turns, Some(2));
    assert_eq!(eleven.compactions, Some(2));
    assert_eq!(eleven.peak_context_tokens, Some(173_801));
}

#[tokio::test]
async fn a_subagent_never_changes_the_coordinators_peak_compactions_or_inbound_turns() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    std::fs::write(projects_dir.join("sess-ctx.jsonl"), SESSION).unwrap();
    let subagents = projects_dir.join("sess-ctx").join("subagents");
    std::fs::create_dir_all(&subagents).unwrap();
    // Subagent transcripts do not necessarily mark their own records as
    // sidechain: the file they live in is what says whose context it is.
    std::fs::write(
        subagents.join("agent-explore.jsonl"),
        concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T10:10:00Z","message":{"id":"msg_sub","model":"claude-haiku-4-5","usage":{"input_tokens":5,"output_tokens":5,"cache_creation_input_tokens":0,"cache_read_input_tokens":999000}}}"#,
            "\n",
            r#"{"type":"system","subtype":"compact_boundary","uuid":"sub-boundary","timestamp":"2026-11-25T10:11:00Z"}"#,
            "\n",
            r#"{"type":"user","uuid":"sub-peer","timestamp":"2026-11-25T10:12:00Z","origin":{"kind":"peer"},"message":{"role":"user","content":"hi"}}"#,
            "\n",
        ),
    )
    .unwrap();

    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context(&working_dir, &claude_config))
        .await
        .unwrap();
    let records = coordinator_runs(&db);
    let opus: Vec<&UsageRunRecord> = records
        .iter()
        .filter(|r| r.run_model.as_deref() == Some("claude-opus-5-5"))
        .collect();
    assert_eq!(opus.len(), 2);
    for record in &opus {
        assert!(record.peak_context_tokens.is_some_and(|peak| peak <= 173_801));
    }
    assert_eq!(opus.iter().filter_map(|r| r.compactions).sum::<i64>(), 2);
    assert_eq!(opus.iter().filter_map(|r| r.inbound_turns).sum::<i64>(), 2);
    // The subagent's own tokens are still the coordinator's spend...
    let haiku = records
        .iter()
        .find(|r| r.run_model.as_deref() == Some("claude-haiku-4-5"))
        .expect("subagent slice");
    assert_eq!(haiku.cache_read_tokens, Some(999_000));
    // ...but it has no prompt of the coordinator's context to report, and its
    // events are its own.
    assert_eq!(haiku.compactions, Some(0));
    assert_eq!(haiku.inbound_turns, Some(0));
    assert_eq!(haiku.peak_context_tokens, Some(0));
}

#[tokio::test]
async fn a_call_whose_prompt_size_is_missing_makes_the_peak_unknown_not_smaller() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    // The second call omits `cache_read_input_tokens`, so its prompt size is
    // not exposed. The first call is known, but the unseen call could be the
    // larger one.
    std::fs::write(
        projects_dir.join("sess-unknown.jsonl"),
        concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T10:01:00Z","message":{"id":"m1","model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":1,"cache_creation_input_tokens":10,"cache_read_input_tokens":20}}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-11-25T10:02:00Z","message":{"id":"m2","model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":1,"cache_creation_input_tokens":10}}}"#,
            "\n",
        ),
    )
    .unwrap();
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context(&working_dir, &claude_config))
        .await
        .unwrap();
    let records = coordinator_runs(&db);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].peak_context_tokens, None);
    assert_eq!(records[0].compactions, Some(0));
}

#[tokio::test]
async fn the_figures_match_the_worker_definitions_on_the_same_recorded_transcript() {
    // The coordinator capture and worker runs read calls through one rule. The
    // recorded worker transcript has a synthetic record, a sidechain record and
    // two compactions; its peak is the largest top-level prompt.
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    std::fs::write(projects_dir.join("sess-parity.jsonl"), COMPACTED_WORKER_RUN).unwrap();
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &context(&working_dir, &claude_config))
        .await
        .unwrap();
    let records = coordinator_runs(&db);
    let peak = records.iter().filter_map(|r| r.peak_context_tokens).max();
    assert_eq!(peak, Some(1 + 150_000 + 23_800));
    assert_eq!(records.iter().filter_map(|r| r.compactions).sum::<i64>(), 2);
    assert!(
        records.iter().all(|r| r.peak_context_tokens.is_some()),
        "no unknown call in this transcript"
    );
}

#[tokio::test]
async fn experiment_arms_are_recorded_once_when_a_session_is_first_captured() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    let transcript = projects_dir.join("sess-arms.jsonl");
    std::fs::write(&transcript, SESSION).unwrap();

    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    let first = with_launch_arms(
        context(&working_dir, &claude_config),
        r#"{"coordinator_autocompact":"treatment"}"#,
    );
    recorder.sync(&db, &first).await.unwrap();
    let records = coordinator_runs(&db);
    assert!(
        records
            .iter()
            .all(|r| r.experiment_arms.as_deref() == Some(r#"{"coordinator_autocompact":"treatment"}"#))
    );

    // The flag flips and the transcript grows: the session keeps the arms it
    // started under, and so does the slice that new activity creates.
    append_line(
        &transcript,
        r#"{"type":"assistant","timestamp":"2026-11-25T12:05:00Z","message":{"id":"msg_f","model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
    );
    let later = with_launch_arms(
        context(&working_dir, &claude_config),
        r#"{"coordinator_autocompact":"control"}"#,
    );
    recorder.sync(&db, &later).await.unwrap();
    let records = coordinator_runs(&db);
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .all(|r| r.experiment_arms.as_deref() == Some(r#"{"coordinator_autocompact":"treatment"}"#))
    );
}

#[tokio::test]
async fn a_session_captured_without_launch_arms_stays_not_recorded() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    std::fs::write(projects_dir.join("sess-none.jsonl"), SESSION).unwrap();

    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder
        .sync(&db, &context(&working_dir, &claude_config))
        .await
        .unwrap();
    let late = with_launch_arms(
        context(&working_dir, &claude_config),
        r#"{"coordinator_autocompact":"treatment"}"#,
    );
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &late)
        .await
        .unwrap();
    let records = coordinator_runs(&db);
    assert!(
        records.iter().all(|r| r.experiment_arms.is_none()),
        "arms learned after the first capture cannot be attributed to the sessions already measured"
    );
}

#[tokio::test]
async fn a_historical_transcript_with_no_launch_evidence_stays_not_recorded() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    std::fs::write(projects_dir.join("sess-hist.jsonl"), SESSION).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // Spawn is in the future of this file's creation, so the transcript is
    // not the live session and has no launch record to copy arms from.
    let mut live = live_record("tok-live", "opus", now + 600);
    live.experiment_arms = Some(r#"{"coordinator_autocompact":"treatment"}"#.to_owned());
    let ctx = CoordinatorUsageContext::builder()
        .working_directory(working_dir)
        .claude_config_dir(claude_config)
        .live_record(live)
        .now_epoch_s(now)
        .build();

    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &ctx)
        .await
        .unwrap();
    let records = coordinator_runs(&db);
    assert!(
        !records.is_empty(),
        "the historical transcript is still captured for tokens"
    );
    assert!(
        records.iter().all(|r| r.experiment_arms.is_none()),
        "a transcript discovered without launch evidence stays not_recorded, even when the live spawn has arms"
    );
}

#[tokio::test]
async fn a_flag_flip_before_first_capture_still_records_the_launch_arms() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    std::fs::write(projects_dir.join("sess-launch.jsonl"), SESSION).unwrap();

    // Launch stored treatment. Live flags would now say control; capture
    // reads the spawn record, not the current flags.
    let ctx = with_launch_arms(
        context(&working_dir, &claude_config),
        r#"{"coordinator_autocompact":"treatment"}"#,
    );
    CoordinatorUsageRecorder::for_claude_transcripts()
        .sync(&db, &ctx)
        .await
        .unwrap();
    let records = coordinator_runs(&db);
    assert!(
        records
            .iter()
            .all(|r| r.experiment_arms.as_deref() == Some(r#"{"coordinator_autocompact":"treatment"}"#)),
        "the first capture copies the arms written at spawn, not whatever flags are on now"
    );
}

#[tokio::test]
async fn observed_context_tracks_latest_main_call_ignoring_sidechain_and_reflecting_compaction_drop() {
    let (_db_dir, db) = boss_work_db::test_support::open_db();
    let dir = TempDir::new().unwrap();
    let (working_dir, claude_config, projects_dir) = setup_projects_dir(&dir);
    let transcript = projects_dir.join("sess-latest.jsonl");

    // Turn 1: main-session context grows past 150k (1 + 10_000 + 150_000 = 160_001).
    let main_over = r#"{"type":"assistant","timestamp":"2026-11-25T10:01:00Z","message":{"id":"msg_1","model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_creation_input_tokens":10000,"cache_read_input_tokens":150000,"output_tokens":50}}}"#;
    // A huge sidechain / subagent prompt must not replace the main-session reading.
    let sidechain_huge = r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-11-25T10:02:00Z","message":{"id":"msg_sub","model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_creation_input_tokens":5000,"cache_read_input_tokens":900000,"output_tokens":50}}}"#;
    std::fs::write(&transcript, format!("{main_over}\n{sidechain_huge}\n")).unwrap();

    let ctx = context(&working_dir, &claude_config);
    let recorder = CoordinatorUsageRecorder::for_claude_transcripts();
    recorder.sync(&db, &ctx).await.unwrap();

    assert_eq!(recorder.observed_context_tokens_for("tok-context"), Some(160_001));
    assert_eq!(
        recorder.observed_context_tokens_for("other-token"),
        None,
        "a reading belongs only to its own spawn token"
    );

    // An unchanged poll still keeps the latest reading available.
    recorder.sync(&db, &ctx).await.unwrap();
    assert_eq!(recorder.observed_context_tokens_for("tok-context"), Some(160_001));

    // After compaction, a smaller main-session call replaces the latest reading
    // even though the session's historical peak stays 160_001.
    let compact_boundary =
        r#"{"type":"system","subtype":"compact_boundary","uuid":"cmp-1","timestamp":"2026-11-25T10:03:00Z"}"#;
    let main_after_compact = r#"{"type":"assistant","timestamp":"2026-11-25T10:04:00Z","message":{"id":"msg_2","model":"claude-opus-5-5","usage":{"input_tokens":1,"cache_creation_input_tokens":2000,"cache_read_input_tokens":38000,"output_tokens":50}}}"#;
    append_line(&transcript, compact_boundary);
    append_line(&transcript, main_after_compact);

    recorder.sync(&db, &ctx).await.unwrap();
    assert_eq!(
        recorder.observed_context_tokens_for("tok-context"),
        Some(40_001),
        "latest observed context drops after compaction instead of staying pinned at peak"
    );
}

#[test]
fn coordinator_cost_records_carry_launched_model_into_top_run_caveats() {
    let (_dir, db) = boss_work_db::test_support::open_db();
    db.upsert_coordinator_session_usage(
        &CoordinatorSessionSnapshot::builder()
            .session_id("inferred")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("inferred")
                    .source("claude_transcript")
                    .driver("claude")
                    .launched_model("opus")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_610)
                    .last_event_at(3_900)
                    .input_tokens(10)
                    .output_tokens(0)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .build(),
            ])
            .build(),
    )
    .unwrap();
    db.upsert_coordinator_session_usage(
        &CoordinatorSessionSnapshot::builder()
            .session_id("synth")
            .slices(vec![
                CoordinatorUsageSlice::builder()
                    .session_id("synth")
                    .source("claude_transcript")
                    .driver("claude")
                    .launched_model("sonnet")
                    .bucket_start_epoch_s(3_600)
                    .first_event_at(3_610)
                    .last_event_at(3_900)
                    .model(boss_run_cost_capture::SYNTHETIC_MODEL)
                    .input_tokens(5)
                    .output_tokens(0)
                    .cache_creation_tokens(0)
                    .cache_read_tokens(0)
                    .build(),
            ])
            .build(),
    )
    .unwrap();

    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 2);
    let by_session = |suffix: &str| records.iter().find(|r| r.execution_id.ends_with(suffix)).unwrap();
    assert_eq!(by_session("inferred").model, None);
    assert_eq!(by_session("inferred").execution_model.as_deref(), Some("opus"));
    assert_eq!(
        by_session("synth").model.as_deref(),
        Some(boss_run_cost_capture::SYNTHETIC_MODEL)
    );
    assert_eq!(by_session("synth").execution_model.as_deref(), Some("sonnet"));

    let top = boss_cost_report::build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
    let detail = |suffix: &str, code: &str| {
        top.rows
            .iter()
            .find(|r| r.execution_id.ends_with(suffix))
            .unwrap()
            .caveats
            .iter()
            .find(|c| c.code == code)
            .and_then(|c| c.detail.clone())
    };
    assert_eq!(detail("inferred", "model_from_launch_tuple").as_deref(), Some("opus"));
    assert_eq!(detail("synth", "synthetic_model").as_deref(), Some("sonnet"));
}
