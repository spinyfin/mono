//! Small frames against a bulk frame that is already being written.
//!
//! `small_replies_overtake_bulk_frames_in_flight` doubles as the latency
//! measurement. By default it uses a small board and an unpaced reader. For
//! production-shaped numbers run it with `--test_output=all` and
//! `--test_env=BOSS_FRAME_BOARD_MB=70 --test_env=BOSS_FRAME_USAGE_MB=33`, and
//! set `BOSS_FRAME_READ_KBPS` to pace the reader like a busy app.

use super::*;
use crate::app::session_writer::SessionWriter;
use boss_feature_flags::{FeatureFlagsStore, INTERLEAVED_APP_FRAMES_FLAG};
use boss_frame_lanes::{BulkFlow, Lane, MAX_FRAGMENT_BYTES, MAX_OVERTAKING_BYTES, Reassembler};
use boss_protocol::work_tree_delta::WorkTreeUpdate;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const MIB: usize = 1024 * 1024;

/// A board shaped like the real one: thousands of tasks, most of whose bytes
/// are markdown descriptions.
fn board(request_id: &str, bytes: usize) -> FrontendEventEnvelope {
    let paragraph = "Workers \"stall\" when `the queue` backs up.\n\n- check the log\n- é 漢字\n";
    let description = paragraph.repeat(60);
    let tasks: Vec<_> = (0..bytes / serde_json::to_string(&description).unwrap().len() + 1)
        .map(|i| {
            serde_json::json!({
                "id": format!("task_{i:08}"), "short_id": i, "name": format!("Task number {i}"),
                "status": "done", "kind": "chore", "description": description,
            })
        })
        .collect();
    FrontendEventEnvelope::response(
        request_id,
        FrontendEvent::WorkTreeUpdate {
            update: WorkTreeUpdate {
                product_id: "prod".into(),
                sequence: 1,
                base_sequence: None,
                changes: serde_json::json!({ "tasks": { "upserts": tasks } }),
            },
        },
    )
}

/// A 20 KB reply, the size of the history reply that waited behind a board.
fn small_reply(request_id: &str) -> FrontendEventEnvelope {
    FrontendEventEnvelope::response(
        request_id,
        FrontendEvent::Error {
            message: "h".repeat(20 * 1024),
        },
    )
}

/// One session writing to a real Unix socket, and the app's end of it.
struct Session {
    sink: Arc<SessionSink>,
    flags: Arc<FeatureFlagsStore>,
    client: BufReader<UnixStream>,
    reassembler: Reassembler,
    /// Dropped with the session: the flag directory and the shutdown signal.
    _guards: (tempfile::TempDir, oneshot::Receiver<()>),
}

impl Session {
    fn open(negotiated: bool) -> Self {
        let (tx, shutdown) = oneshot::channel();
        let sink = Arc::new(SessionSink::new(tx, crate::app::frontend_metrics::test_registry()));
        let state = tempfile::tempdir().unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(state.path().join("flags.toml")));
        if negotiated {
            let flags = flags.clone();
            sink.interleave
                .negotiate(move || flags.is_enabled(boss_feature_flags::INTERLEAVED_APP_FRAMES_FLAG));
        }
        let (engine, app) = UnixStream::pair().unwrap();
        tokio::spawn(
            SessionWriter::builder()
                .sink(sink.clone())
                .writer(engine)
                .session_id("interleaved".into())
                .peer_is_worker(false)
                .peer_is_progression(false)
                .feature_flags(flags.clone())
                .build()
                .run(),
        );
        Self {
            sink,
            flags,
            client: BufReader::with_capacity(MAX_FRAGMENT_BYTES, app),
            reassembler: Reassembler::default(),
            _guards: (state, shutdown),
        }
    }

    fn enqueue(&self, envelope: FrontendEventEnvelope) {
        assert_eq!(self.sink.enqueue(envelope), EnqueueOutcome::Enqueued);
    }

    async fn unit(&mut self) -> Vec<u8> {
        let mut unit = Vec::new();
        self.client.read_until(b'\n', &mut unit).await.unwrap();
        assert_eq!(unit.pop(), Some(b'\n'));
        unit
    }

    /// The next complete frame, and how many units it took to get it.
    async fn frame(&mut self) -> (Lane, serde_json::Value, usize) {
        for units in 1.. {
            let unit = self.unit().await;
            if let Some((lane, json)) = self.reassembler.push(&unit) {
                return (lane, serde_json::from_slice(&json).unwrap(), units);
            }
        }
        unreachable!()
    }
}

fn env_number(name: &str) -> Option<usize> {
    std::env::var(name).ok().map(|value| value.parse().unwrap())
}

/// Ask for small replies while bulk frames are being written. Returns the
/// latency of each, in milliseconds, and the order in which frames completed.
async fn probe(negotiated: bool) -> (Vec<f64>, Vec<String>) {
    let mut session = Session::open(negotiated);
    session.enqueue(board("board", env_number("BOSS_FRAME_BOARD_MB").unwrap_or(8) * MIB));
    session.enqueue(board("usage", env_number("BOSS_FRAME_USAGE_MB").unwrap_or(4) * MIB));
    let pace = env_number("BOSS_FRAME_READ_KBPS").map(|kbps| (kbps * 1024) as f64);

    // The board is on the wire before the first small frame is requested.
    session.client.fill_buf().await.unwrap();
    let started = std::time::Instant::now();
    let mut read = 0usize;
    let mut asked = std::collections::HashMap::new();
    let mut next_probe = 0;
    let mut latencies = Vec::new();
    let mut order = Vec::new();
    let mut line = Vec::new();
    const PROBES: usize = 5;
    while order.len() < 2 + 2 * PROBES {
        // Spread the probes over the bulk transfer.
        if next_probe < PROBES && read >= next_probe * MIB {
            let (history, inventory) = (format!("history-{next_probe}"), format!("inventory-{next_probe}"));
            session.enqueue(small_reply(&history));
            session.enqueue(engine_request_envelope(&inventory));
            asked.insert(history, std::time::Instant::now());
            asked.insert(inventory, std::time::Instant::now());
            next_probe += 1;
        }
        let buffer = session.client.fill_buf().await.unwrap();
        assert!(!buffer.is_empty(), "the session ended early");
        let end = buffer.iter().position(|byte| *byte == b'\n');
        let consumed = end.map_or(buffer.len(), |end| end + 1);
        line.extend_from_slice(&buffer[..end.unwrap_or(buffer.len())]);
        session.client.consume(consumed);
        read += consumed;
        if let Some(pace) = pace {
            let due = std::time::Duration::from_secs_f64(read as f64 / pace);
            tokio::time::sleep(due.saturating_sub(started.elapsed())).await;
        }
        if end.is_none() {
            continue;
        }
        let unit = std::mem::take(&mut line);
        let Some((_, json)) = session.reassembler.push(&unit) else {
            continue;
        };
        let received = std::time::Instant::now();
        let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let id = json["request_id"]
            .as_str()
            .or_else(|| json["payload"]["request_id"].as_str())
            .unwrap()
            .to_owned();
        if let Some(asked) = asked.get(&id) {
            latencies.push(received.duration_since(*asked).as_secs_f64() * 1000.0);
        }
        order.push(id);
    }
    println!("{read} bytes in {:.2} s", started.elapsed().as_secs_f64());
    (latencies, order)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_replies_overtake_bulk_frames_in_flight() {
    let (before, whole) = probe(false).await;
    let (after, interleaved) = probe(true).await;
    let worst = |latencies: &[f64]| latencies.iter().copied().fold(0.0, f64::max);
    println!(
        "whole frames: worst {:.1} ms, all {before:.1?}, order {whole:?}",
        worst(&before)
    );
    println!(
        "interleaved:  worst {:.1} ms, all {after:.1?}, order {interleaved:?}",
        worst(&after)
    );

    assert_eq!(
        whole[0], "board",
        "without interleaving a started frame blocks the rest"
    );
    let bulk: Vec<_> = interleaved
        .iter()
        .filter(|id| ["board", "usage"].contains(&id.as_str()))
        .collect();
    assert_eq!(bulk, ["board", "usage"], "bulk frames keep their order");
    let board_done = interleaved.iter().position(|id| id == "board").unwrap();
    assert_eq!(
        board_done,
        interleaved.len() - 2,
        "every small frame passed the board: {interleaved:?}"
    );
}

#[tokio::test]
async fn a_small_frame_waits_for_at_most_the_fragments_already_buffered() {
    let mut session = Session::open(true);
    let expected = serde_json::to_value(board("board", 4 * MIB)).unwrap();
    session.enqueue(board("board", 4 * MIB));
    let first = session.unit().await;
    assert_eq!(first[0], b'+');
    assert!(session.reassembler.push(&first).is_none());

    session.enqueue(small_reply("history"));
    let (lane, history, units) = session.frame().await;
    assert_eq!(
        (lane, history["request_id"].as_str()),
        (Lane::Overtaking, Some("history"))
    );
    // What the socket and the reader had already buffered, plus the fragment
    // the writer was in.
    assert!(units <= 8, "waited behind {units} units");

    let (lane, received, _) = session.frame().await;
    assert_eq!(lane, Lane::Ordered);
    assert!(received == expected, "the board is reassembled intact");
}

#[tokio::test]
async fn turning_the_flag_off_restores_whole_frames() {
    let mut session = Session::open(true);
    session.flags.set(INTERLEAVED_APP_FRAMES_FLAG, false).unwrap();
    let frames = [board("board", MIB), small_reply("history")];
    for frame in &frames {
        session.enqueue(frame.clone());
    }
    for frame in frames {
        assert!(session.unit().await == serde_json::to_vec(&frame).unwrap());
    }
}

#[tokio::test]
async fn a_held_bulk_lane_still_lets_small_frames_through() {
    let mut session = Session::open(true);
    session.sink.set_bulk_flow(BulkFlow::Hold);
    session.enqueue(board("board", MIB));
    for id in ["first", "second"] {
        session.enqueue(small_reply(id));
        let (lane, frame, units) = session.frame().await;
        assert_eq!(
            (lane, frame["request_id"].as_str(), units),
            (Lane::Overtaking, Some(id), 1)
        );
    }
    session.sink.set_bulk_flow(BulkFlow::Release);
    assert_eq!(session.frame().await.1["request_id"], "board");
}

#[tokio::test(start_paused = true)]
async fn a_hold_that_is_never_released_expires() {
    let mut session = Session::open(true);
    session.sink.set_bulk_flow(BulkFlow::Hold);
    session.enqueue(board("board", MIB));
    assert_eq!(session.frame().await.1["request_id"], "board");
}

/// The release arrives on the same socket the request reader has stopped
/// reading, so honouring the hold would deadlock the session.
#[tokio::test]
async fn a_hold_yields_when_the_request_reader_is_waiting_for_room() {
    let mut session = Session::open(true);
    session.sink.set_bulk_flow(BulkFlow::Hold);
    for i in 0..MAX_SESSION_QUEUE {
        session.enqueue(FrontendEventEnvelope::response(
            format!("reply-{i}"),
            FrontendEvent::ProductsList { products: vec![] },
        ));
    }
    let sink = session.sink.clone();
    let reader = tokio::spawn(async move { sink.wait_for_response_headroom(1).await });
    for i in 0..MAX_SESSION_QUEUE {
        assert_eq!(session.frame().await.1["request_id"], format!("reply-{i}"));
    }
    reader.await.unwrap();
}

fn hold_is_in_force(session: &Session) -> bool {
    let queue = session.sink.queue.lock().unwrap();
    queue.bulk_hold.remaining(queue.closed).is_some()
}

/// A hold excuses a session from the stuck-client disconnect, so it must not
/// take on one that is not interleaving.
#[tokio::test]
async fn a_hold_has_no_effect_on_a_session_that_does_not_interleave() {
    let session = Session::open(false);
    session.sink.set_bulk_flow(BulkFlow::Hold);
    assert!(!hold_is_in_force(&session));

    let session = Session::open(true);
    session.sink.set_bulk_flow(BulkFlow::Hold);
    assert!(hold_is_in_force(&session));
    session.flags.set(INTERLEAVED_APP_FRAMES_FLAG, false).unwrap();
    session.enqueue(small_reply("after"));
    assert!(!hold_is_in_force(&session));
}

#[tokio::test]
async fn a_kind_with_an_oversize_reply_stays_in_order_from_then_on() {
    let mut session = Session::open(true);
    let error = |id: &str, bytes: usize| {
        FrontendEventEnvelope::response(
            id,
            FrontendEvent::Error {
                message: "h".repeat(bytes),
            },
        )
    };
    session.enqueue(error("oversize", MAX_OVERTAKING_BYTES));
    session.enqueue(error("later", 10));
    session.enqueue(FrontendEventEnvelope::response(
        "other kind",
        FrontendEvent::WorkError { message: "no".into() },
    ));
    for (id, expected) in [
        ("other kind", Lane::Overtaking),
        ("oversize", Lane::Ordered),
        ("later", Lane::Ordered),
    ] {
        let (lane, frame, _) = session.frame().await;
        assert_eq!((lane, frame["request_id"].as_str()), (expected, Some(id)));
    }
}

#[tokio::test]
async fn the_app_turns_interleaving_on_by_registering_the_capability() {
    let (state, _dir) = test_server_state();
    let (client, server) = UnixStream::pair().unwrap();
    let connection = tokio::spawn(handle_frontend_connection(server, state, None));
    let (read, mut write) = client.into_split();
    let mut lines = BufReader::new(read).lines();
    let history =
        r#"{"request_id":"history","payload":{"type":"get_work_item_history","work_item_id":"task_missing"}}"#;
    let register = r#"{"request_id":"register","payload":{"type":"register_capabilities","capability_ids":["interleaved_frames_v1"]}}"#;
    let mut reassembler = Reassembler::default();
    for (request, id, expected) in [
        // From a client that has not registered: still not an error.
        ("~hold", "", Lane::Ordered),
        (history, "history", Lane::Ordered),
        (register, "register", Lane::Ordered),
        // The control lines are not requests, so neither gets an error reply.
        ("~hold\n~release", "", Lane::Ordered),
        (history, "history", Lane::Overtaking),
    ] {
        write.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        while !id.is_empty() {
            let line = lines.next_line().await.unwrap().expect("the session ended early");
            let Some((lane, json)) = reassembler.push(line.as_bytes()) else {
                continue;
            };
            let json: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_ne!(json["payload"]["type"], "error", "{json}");
            if json["request_id"] == id {
                assert_eq!(lane, expected, "{request}");
                break;
            }
        }
    }
    drop((lines, write));
    connection.await.unwrap().unwrap();
}
