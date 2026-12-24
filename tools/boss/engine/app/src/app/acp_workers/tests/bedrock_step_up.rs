//! Replays recorded Bedrock traffic through the production sweep: a live ACP
//! worker, its throttle sidecar, the monitor, and the persisted limiter. Only
//! the clock is injected.

use boss_engine_runtime::config::{RuntimeConfig, WorkConfig};
use boss_engine_utils::epoch_time::NowGuard;

use super::*;
use crate::app::test_api::TestServer;

mod opencode_path;
mod run_end;

/// 2026-12-23 00:00 CET, the day the traffic was recorded.
const DAY_START_S: i64 = 1_797_980_400;
/// Coarser than the production two seconds, to keep a day's replay short.
const SWEEP_STEP_S: i64 = 10;

const fn at(hour: i64, minute: i64) -> i64 {
    DAY_START_S + (hour * 60 + minute) * 60
}

/// One recorded run. Its responses are spread evenly over its span;
/// `throttled_before` lists how many admitted responses precede each 429.
struct RecordedRun {
    span: (i64, i64),
    admitted: usize,
    throttled_before: &'static [usize],
}

const RUN_1: RecordedRun = RecordedRun {
    span: (at(12, 54), at(13, 14)),
    admitted: 50,
    throttled_before: &[10, 25, 40],
};
const RUN_2: RecordedRun = RecordedRun {
    span: (at(14, 38), at(15, 0)),
    admitted: 59,
    throttled_before: &[12, 30, 55],
};
const RUN_3: RecordedRun = RecordedRun {
    span: (at(15, 36), at(17, 56)),
    admitted: 117,
    throttled_before: &[15, 40, 70],
};
const RUN_4: RecordedRun = RecordedRun {
    span: (at(21, 50), at(23, 16)),
    admitted: 105,
    throttled_before: &[20, 50, 85, 95],
};

impl RecordedRun {
    /// `(epoch ms, HTTP status)` of every response, in order.
    fn responses(&self) -> Vec<(i64, u16)> {
        let mut statuses = Vec::new();
        for index in 0..self.admitted {
            if self.throttled_before.contains(&index) {
                statuses.push(429);
            }
            statuses.push(200);
        }
        let (start, end) = self.span;
        let slots = i64::try_from(statuses.len()).unwrap() + 1;
        statuses
            .into_iter()
            .zip(1..)
            .map(|(status, slot)| (start * 1000 + (end - start) * 1000 * slot / slots, status))
            .collect()
    }
}

/// An engine outage during a run: the engine stops at `stopped`, a new one
/// sweeps from `started`, and the worker is only re-adopted at `readopted`.
struct Restart {
    stopped: i64,
    started: i64,
    readopted: i64,
}

/// Engines started one after another over the same database.
struct Replay {
    dir: tempfile::TempDir,
    clock: NowGuard,
    server: Arc<ServerState>,
    runs: u8,
    /// When the limit was first seen above 1.
    raised_at: Option<i64>,
}

impl Replay {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let clock = NowGuard::set(DAY_START_S);
        let server = Self::engine(&dir);
        Self {
            dir,
            clock,
            server,
            runs: 0,
            raised_at: None,
        }
    }

    fn engine(dir: &tempfile::TempDir) -> Arc<ServerState> {
        let work = WorkConfig::builder()
            .cwd(dir.path().to_path_buf())
            .db_path(dir.path().join("state.db"))
            .build();
        let config = Arc::new(RuntimeConfig::from_parts(work, None));
        TestServer::from_config(config, Default::default()).inner.clone()
    }

    async fn sweep(&mut self, now: i64) {
        self.clock.set_to(now);
        let mut storming = false;
        self.server.sweep_bedrock_throttle(&mut storming).await;
        assert!(!storming, "the recorded traffic never stormed");
        if self.raised_at.is_none() && self.limit() > 1 {
            self.raised_at = Some(now);
        }
    }

    fn limit(&self) -> u32 {
        self.server.work_db.bedrock_concurrency_status().unwrap().limit
    }

    async fn play(&mut self, run: &RecordedRun, restart: Option<Restart>) {
        self.runs += 1;
        let run_id = format!("run-recorded-{}", self.runs);
        let host = FakeAcpHost::start(vec![ScriptedTurn::held("end_turn")]).await;
        let sidecar = host.launch(true).throttle_events_path().unwrap();
        let mut pending = VecDeque::from(run.responses());
        let mut write_until = |now: i64| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&sidecar)
                .unwrap();
            while let Some((ts_ms, status)) = pending.pop_front_if(|(ts_ms, _)| *ts_ms <= now * 1000) {
                let (streak, backoff_ms) = if status == 429 { (1, 2000) } else { (0, 0) };
                writeln!(
                    file,
                    r#"{{"ts_ms":{ts_ms},"call_id":"c","status":{status},"streak":{streak},"backoff_ms":{backoff_ms}}}"#
                )
                .unwrap();
            }
        };

        let (start, end) = run.span;
        self.clock.set_to(start);
        let _tmux = attach_recording_tmux(&self.server, &run_id, self.runs);
        self.server
            .start_acp_worker_session(&run_id, host.launch(true), "brief".to_owned())
            .await
            .expect("ACP session should start");
        host.wait_for_prompt_count(1).await;

        let mut now = start;
        if let Some(restart) = restart {
            while now < restart.stopped {
                write_until(now);
                self.sweep(now).await;
                now += SWEEP_STEP_S;
            }
            self.server = Self::engine(&self.dir);
            now = restart.started;
            while now < restart.readopted {
                write_until(now);
                self.sweep(now).await;
                now += SWEEP_STEP_S;
            }
            self.clock.set_to(now);
            let _tmux = attach_recording_tmux(&self.server, &run_id, self.runs);
            self.server
                .readopt_acp_worker_session(&run_id, host.launch(true), Some(current_pid()))
                .await
                .expect("takeover should succeed");
        }
        while now <= end {
            write_until(now);
            self.sweep(now).await;
            now += SWEEP_STEP_S;
        }
        assert!(self.server.acp_workers.remove(&run_id).is_some());
        self.sweep(now).await;
    }

    fn assert_raised_between(&self, from: i64, to: i64) {
        let progress = self.server.work_db.bedrock_concurrency_status().unwrap();
        let raised_at = self
            .raised_at
            .unwrap_or_else(|| panic!("the limit was never raised: {progress:?}"));
        assert!((from..=to).contains(&raised_at), "raised at {raised_at}: {progress:?}");
        assert_eq!(progress.limit, 2);
    }
}

#[tokio::test]
async fn recorded_traffic_raises_the_limit_when_its_first_window_fills() {
    let mut replay = Replay::new();
    replay.play(&RUN_1, None).await;
    assert_eq!(replay.limit(), 1);
    replay.play(&RUN_2, None).await;
    replay.assert_raised_between(at(14, 50), at(15, 0));
}

#[tokio::test]
async fn an_engine_restart_mid_window_and_a_late_readoption_do_not_delay_the_raise() {
    let mut replay = Replay::new();
    replay.play(&RUN_1, None).await;
    let restart = Restart {
        stopped: at(14, 42),
        started: at(14, 46),
        readopted: at(14, 50),
    };
    replay.play(&RUN_2, Some(restart)).await;
    replay.assert_raised_between(at(14, 50), at(15, 0));
}

/// The day as it happened: runs 1 to 3 were made while the maximum was still
/// 1, and the upgrade that raised it to 2 restarted the engine. They fill two
/// windows at the old maximum and leave 26 admitted responses, so run 4 has to
/// add 74. Spread evenly, its 74th comes just before 22:50; without the
/// carried progress it would need 100, which it reaches at about 23:11.
#[tokio::test]
async fn traffic_recorded_at_the_old_maximum_counts_once_the_maximum_is_raised() {
    let mut replay = Replay::new();
    replay.server.work_db.set_bedrock_max_workers(1).unwrap();
    for run in [&RUN_1, &RUN_2, &RUN_3] {
        replay.play(run, None).await;
    }
    replay.server.work_db.set_bedrock_max_workers(2).unwrap();
    assert_eq!(replay.limit(), 1, "a higher maximum alone must not raise the limit");
    let restart = Restart {
        stopped: at(22, 0),
        started: at(22, 8),
        readopted: at(22, 10),
    };
    replay.play(&RUN_4, Some(restart)).await;
    replay.assert_raised_between(at(22, 48), at(22, 52));
}
