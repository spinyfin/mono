//! Simulated drain of a large follow-up backlog through the timeout sweep and
//! a one-at-a-time coordinator, under both deadline bases.

use boss_protocol::{CreateExecutionInput, ExecutionKind, GatekeeperDisposition, GatekeeperEventState, ProposalKind};

use super::*;
use crate::test_support::{create_active_chore, create_product, open_db};
use crate::work::{ProposalApplyFlags, SubmitWorkerProposalInput};

/// Synthetic clock origin, far past any real wall-clock value so rows written
/// with the real clock are recognisable and can be rebased onto it.
const CLOCK0: i64 = 10_000_000_000;
const REAL_CLOCK_CEILING: i64 = 5_000_000_000;
const TICK_SECS: i64 = 15;
/// Evaluation takes two ticks (30s), so a backlog of N events needs 30*N
/// seconds of coordinator time.
const EVAL_TICKS: i64 = 2;

fn start_execution(db: &WorkDb, chore: &str) -> String {
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.to_owned())
                .kind(ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    db.start_execution_run(&exec.id, "w", "s", "lease", "ws", "/tmp/ws")
        .unwrap();
    exec.id
}

fn stage_followup_groups(db: &WorkDb, product: &str, count: usize) {
    for i in 0..count {
        let origin = create_active_chore(db, product, &format!("Backlog origin {i}"));
        let exec = start_execution(db, &origin);
        let payload = serde_json::json!({
            "proposed_name": format!("Follow-up {i}"),
            "proposed_description": "Remove an unused helper.",
            "rationale": "Spotted nearby"
        })
        .to_string();
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &exec,
                work_item_id: &origin,
                kind: ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: &format!("sim-{i}"),
            },
            ProposalApplyFlags::default(),
        )
        .unwrap()
        .unwrap();
    }
}

fn rebase_real_timestamps(db: &WorkDb, now: i64) {
    let conn = db.connect().unwrap();
    conn.execute(
        "UPDATE gatekeeper_events SET created_at = ?1 WHERE CAST(created_at AS INTEGER) < ?2",
        rusqlite::params![now.to_string(), REAL_CLOCK_CEILING],
    )
    .unwrap();
    conn.execute(
        "UPDATE gatekeeper_events SET started_at = ?1
         WHERE started_at IS NOT NULL AND CAST(started_at AS INTEGER) < ?2",
        rusqlite::params![now.to_string(), REAL_CLOCK_CEILING],
    )
    .unwrap();
}

fn sweep_with(db: &Arc<WorkDb>, flags: &Arc<FeatureFlagsStore>, max_active: usize) -> GatekeeperTimeoutSweep {
    GatekeeperTimeoutSweep::builder()
        .work_db(db.clone())
        .feature_flags(flags.clone())
        .is_available(Arc::new(|| true))
        .followup_backlog_max_active(max_active)
        .build()
}

fn flags(dir: &tempfile::TempDir, pickup_deadlines: bool) -> Arc<FeatureFlagsStore> {
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    flags.set("background_coordinator", true).unwrap();
    flags.set(GATEKEEPER_PICKUP_DEADLINES_FLAG, pickup_deadlines).unwrap();
    flags
}

#[test]
fn pickup_deadlines_are_default_and_can_be_disabled_at_runtime() {
    let (dir, db) = open_db();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    let sweep = sweep_with(&Arc::new(db), &flags, 4);
    assert_eq!(
        sweep.deadlines(),
        (
            GatekeeperDeadlineBasis::Pickup,
            GATEKEEPER_QUEUE_BOUND_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS
        )
    );
    flags.set(GATEKEEPER_PICKUP_DEADLINES_FLAG, false).unwrap();
    assert_eq!(
        sweep.deadlines(),
        (
            GatekeeperDeadlineBasis::Enqueue,
            GATEKEEPER_QUEUED_DEADLINE_SECS,
            GATEKEEPER_EVALUATION_DEADLINE_SECS
        )
    );
}

#[derive(Debug, Default)]
struct DrainResult {
    resolved: usize,
    timed_out_queued: usize,
    timed_out_evaluating: usize,
    /// Trigger kind of each event in the order the coordinator claimed it.
    claim_order: Vec<GatekeeperTriggerKind>,
}

/// Run the sweep every tick against a coordinator that evaluates one event at
/// a time for [`EVAL_TICKS`] ticks, until nothing is active and nothing is
/// waiting. `live_at_tick` injects one live event on that tick.
async fn drain(
    db: &Arc<WorkDb>,
    sweep: &GatekeeperTimeoutSweep,
    live_at_tick: Option<(i64, &str)>,
    max_ticks: i64,
) -> DrainResult {
    let mut result = DrainResult::default();
    let mut evaluating: Option<(String, i64)> = None;
    for tick in 1..=max_ticks {
        let now = CLOCK0 + tick * TICK_SECS;
        if let Some((at, exec)) = live_at_tick
            && tick == at
        {
            db.enqueue_gatekeeper_live_signal(exec, GatekeeperTriggerKind::LiveBlocked, "{}")
                .unwrap();
            rebase_real_timestamps(db, now);
        }
        let report = sweep.run_pass_report(now).await;
        result.timed_out_queued += report.timed_out_queued + report.timed_out_queue_bound;
        result.timed_out_evaluating += report.timed_out_evaluating;
        rebase_real_timestamps(db, now);

        if let Some((id, picked_up)) = evaluating.clone() {
            match db.get_gatekeeper_event(&id).unwrap().unwrap().state {
                GatekeeperEventState::Evaluating if now - picked_up >= EVAL_TICKS * TICK_SECS => {
                    db.mark_gatekeeper_event_resolved(&id, GatekeeperDisposition::Answered, Some("triaged"), None)
                        .unwrap()
                        .unwrap();
                    result.resolved += 1;
                    evaluating = None;
                }
                GatekeeperEventState::Evaluating => {}
                _ => evaluating = None,
            }
        }
        if evaluating.is_none()
            && let Some(next) = db
                .active_bg_coordinator_events()
                .unwrap()
                .into_iter()
                .find(|e| e.state == GatekeeperEventState::Queued)
            && let Some(claimed) = db.mark_gatekeeper_event_evaluating(&next.id, Some("tok")).unwrap()
        {
            rebase_real_timestamps(db, now);
            result.claim_order.push(claimed.trigger_kind);
            evaluating = Some((claimed.id, now));
        }
        if evaluating.is_none() && db.active_bg_coordinator_events().unwrap().is_empty() {
            let more = sweep.work_db.enqueue_pending_followup_batches(0).unwrap().remaining;
            if more == 0 && live_at_tick.is_none_or(|(at, _)| tick >= at) {
                break;
            }
        }
    }
    result
}

const BACKLOG: usize = 24;

#[tokio::test]
async fn paced_backlog_with_pickup_deadlines_is_evaluated_without_timeouts() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, BACKLOG);
    let sweep = sweep_with(&db, &flags(&dir, true), 4);

    let result = drain(&db, &sweep, None, 400).await;

    assert_eq!(result.resolved, BACKLOG);
    assert_eq!(result.timed_out_queued + result.timed_out_evaluating, 0);
    // 24 events at 30s each is 720s of coordinator time: longer than the legacy
    // 180s queued deadline, so the old enqueue-time clock could not have held.
    assert!(BACKLOG as i64 * EVAL_TICKS * TICK_SECS > GATEKEEPER_QUEUED_DEADLINE_SECS);
}

#[tokio::test]
async fn unpaced_backlog_with_enqueue_deadlines_mass_times_out() {
    // Baseline: an unpaced backlog with enqueue-based deadlines, where every
    // event is queued at once and the queued deadline expires before the
    // coordinator reaches most of them.
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, BACKLOG);
    let sweep = sweep_with(&db, &flags(&dir, false), usize::MAX);

    let result = drain(&db, &sweep, None, 400).await;

    assert!(
        result.timed_out_queued >= BACKLOG / 2,
        "expected most queued events to fail open, got {result:?}"
    );
    assert!(result.resolved < BACKLOG);
}

#[tokio::test]
async fn unpaced_backlog_with_pickup_deadlines_does_not_time_out() {
    // The deadline change alone keeps a within-queue-bound burst from failing
    // open: 24 events x 30s = 720s of drain is under the 900s queue bound.
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, BACKLOG);
    let sweep = sweep_with(&db, &flags(&dir, true), usize::MAX);

    let result = drain(&db, &sweep, None, 400).await;

    assert_eq!(result.resolved, BACKLOG);
    assert_eq!(result.timed_out_queued + result.timed_out_evaluating, 0);
}

#[tokio::test]
async fn paced_backlog_with_enqueue_deadlines_does_not_mass_time_out() {
    // Pacing is unconditional, so with the flag off a burst still only keeps
    // four events waiting and none of them fails open.
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, BACKLOG);
    let sweep = sweep_with(&db, &flags(&dir, false), 4);

    let result = drain(&db, &sweep, None, 400).await;

    assert_eq!(result.resolved, BACKLOG);
    assert_eq!(result.timed_out_queued + result.timed_out_evaluating, 0);
}

#[tokio::test]
async fn live_event_arriving_mid_backlog_is_claimed_next() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, 12);
    let live_chore = create_active_chore(&db, &product, "Live worker");
    let live_exec = start_execution(&db, &live_chore);
    let sweep = sweep_with(&db, &flags(&dir, true), 4);

    // Early enough that most of the 12-event backlog is still waiting.
    let live_tick = 7;
    let result = drain(&db, &sweep, Some((live_tick, live_exec.as_str())), 400).await;

    assert_eq!(result.resolved, 13);
    let live_position = result
        .claim_order
        .iter()
        .position(|kind| *kind == GatekeeperTriggerKind::LiveBlocked)
        .expect("live event was claimed");
    // Events claimed before the live event arrived: one per EVAL_TICKS ticks.
    let claimed_before_live = usize::try_from((live_tick - 1) / EVAL_TICKS).unwrap() + 1;
    assert!(
        live_position <= claimed_before_live,
        "live event waited behind the backlog: claimed at position {live_position}, \
         {claimed_before_live} events were claimed before it arrived",
    );
    assert!(
        live_position < 6,
        "live event must not wait for the backlog: position {live_position}"
    );
}

#[tokio::test]
async fn stuck_queued_event_fails_open_at_queue_bound_through_the_sweep() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    let chore = create_active_chore(&db, &product, "Stuck");
    let exec = start_execution(&db, &chore);
    db.enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    rebase_real_timestamps(&db, CLOCK0);
    let sweep = sweep_with(&db, &flags(&dir, true), 4);

    let before = sweep.run_pass_report(CLOCK0 + GATEKEEPER_QUEUE_BOUND_SECS - 1).await;
    assert_eq!(before, SweepReport::default());
    let after = sweep.run_pass_report(CLOCK0 + GATEKEEPER_QUEUE_BOUND_SECS).await;
    assert_eq!(
        after,
        SweepReport {
            promoted: 1,
            timed_out_queue_bound: 1,
            timed_out_queued: 0,
            timed_out_evaluating: 0
        }
    );
}

#[tokio::test]
async fn picked_up_event_fails_open_when_it_exceeds_the_evaluation_deadline() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    let chore = create_active_chore(&db, &product, "Slow evaluation");
    let exec = start_execution(&db, &chore);
    let outcome = db
        .enqueue_gatekeeper_live_signal(&exec, GatekeeperTriggerKind::LiveBlocked, "{}")
        .unwrap();
    let crate::work::GatekeeperIngressOutcome::Queued { event_id, .. } = outcome else {
        panic!("expected queued event");
    };
    rebase_real_timestamps(&db, CLOCK0);
    // Waited 600s in the queue (past the legacy deadlines, inside the queue
    // bound), then was picked up.
    let picked_up = CLOCK0 + 600;
    db.mark_gatekeeper_event_evaluating(&event_id, Some("tok"))
        .unwrap()
        .unwrap();
    rebase_real_timestamps(&db, picked_up);
    let sweep = sweep_with(&db, &flags(&dir, true), 4);

    let within = sweep
        .run_pass_report(picked_up + GATEKEEPER_EVALUATION_DEADLINE_SECS - 1)
        .await;
    assert_eq!(within, SweepReport::default());
    let past = sweep
        .run_pass_report(picked_up + GATEKEEPER_EVALUATION_DEADLINE_SECS)
        .await;
    assert_eq!(
        past,
        SweepReport {
            promoted: 1,
            timed_out_queued: 0,
            timed_out_evaluating: 1,
            timed_out_queue_bound: 0
        }
    );
    assert_eq!(
        db.get_gatekeeper_event(&event_id).unwrap().unwrap().state,
        GatekeeperEventState::Passthrough
    );
}

#[tokio::test]
async fn requeued_followup_timeout_counts_the_evaluation_deadline() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, 2);
    let sweep = sweep_with(&db, &flags(&dir, false), 1);
    sweep.run_pass_report(CLOCK0).await;
    rebase_real_timestamps(&db, CLOCK0);
    let event = db.active_bg_coordinator_events().unwrap().remove(0);
    db.mark_gatekeeper_event_evaluating(&event.id, Some("tok"))
        .unwrap()
        .unwrap();
    db.requeue_evaluating_gatekeeper_event(&event.id, "session ended")
        .unwrap()
        .unwrap();
    let before = sweep
        .run_pass_report(CLOCK0 + GATEKEEPER_EVALUATION_DEADLINE_SECS - 1)
        .await;
    assert_eq!(before, SweepReport::default());
    let after = sweep
        .run_pass_report(CLOCK0 + GATEKEEPER_EVALUATION_DEADLINE_SECS)
        .await;
    assert_eq!(after.timed_out_evaluating, 1);
    assert_eq!(after.timed_out_queued, 0);
    assert_eq!(after.timed_out_queue_bound, 0);
    let guard = sweep.backlog_drain.lock().unwrap();
    let progress = guard.as_ref().unwrap();
    assert_eq!(progress.timed_out_evaluation_deadline, 1);
    assert_eq!(progress.timed_out_queue_bound, 0);
    assert_eq!(progress.timed_out_queued_deadline, 0);
}

#[tokio::test]
async fn pickup_queue_bound_override_controls_timeout() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, 1);
    let sweep = GatekeeperTimeoutSweep::builder()
        .work_db(db.clone())
        .feature_flags(flags(&dir, true))
        .is_available(Arc::new(|| true))
        .queue_bound_secs(1)
        .build();
    sweep.run_pass_report(CLOCK0).await;
    rebase_real_timestamps(&db, CLOCK0);
    assert_eq!(sweep.run_pass_report(CLOCK0).await, SweepReport::default());
    let report = sweep.run_pass_report(CLOCK0 + 1).await;
    assert_eq!(report.promoted, 1);
    assert_eq!(report.timed_out_queue_bound, 1);
    assert_eq!(report.timed_out_queued + report.timed_out_evaluating, 0);
}

#[tokio::test]
async fn followup_backlog_waits_for_background_coordinator_flag() {
    let (dir, db) = open_db();
    let db = Arc::new(db);
    let product = create_product(&db);
    stage_followup_groups(&db, &product, 1);
    let flags = flags(&dir, true);
    flags.set("background_coordinator", false).unwrap();
    let sweep = sweep_with(&db, &flags, 4);

    for tick in 0..3 {
        sweep.run_pass_report(CLOCK0 + tick * TICK_SECS).await;
    }
    assert!(
        db.active_bg_coordinator_events().unwrap().is_empty(),
        "follow-up groups must not be queued while background_coordinator is off"
    );
    let count: i64 = {
        let conn = db.connect().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM gatekeeper_events WHERE trigger_kind = 'followup_proposals'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(
        count, 0,
        "no followup_proposals event should be created while the coordinator is off"
    );

    flags.set("background_coordinator", true).unwrap();
    sweep.run_pass_report(CLOCK0 + 3 * TICK_SECS).await;
    let events = db.active_bg_coordinator_events().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].trigger_kind, GatekeeperTriggerKind::FollowupProposals);
}
