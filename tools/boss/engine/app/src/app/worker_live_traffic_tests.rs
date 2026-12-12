//! Wire-volume measurement using an isolated engine fixture, real frontend
//! socket writer and 32 simulated workers. Virtual time makes a minute of
//! traffic reproducible without adding a minute to every suite run.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test(start_paused = true)]
async fn worker_frame_bytes_per_simulated_minute() {
    let (state, _dir) = test_server_state_with_fakes();
    let runs = workers(&state);
    let (server, client) = tokio::net::UnixStream::pair().unwrap();
    let connection = tokio::spawn(crate::app::handle_frontend_connection(server, state.clone(), None));
    let (read, mut write) = client.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap(); // Hello
    write.write_all(b"{\"request_id\":\"subscribe\",\"payload\":{\"type\":\"subscribe\",\"topics\":[\"worker.live_states\"]}}\n").await.unwrap();
    line.clear();
    reader.read_line(&mut line).await.unwrap(); // Subscribed
    let guard = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    state.broadcast_live_worker_states().await;
    line.clear();
    reader.read_line(&mut line).await.unwrap();
    let initial_bytes = line.len();
    let initial: FrontendEventEnvelope = serde_json::from_str(&line).unwrap();
    let FrontendEvent::WorkerLiveStatesList { states, sequence, .. } = initial.payload else {
        panic!("initial snapshot")
    };
    let mut last_sequence = sequence;
    let mut model: BTreeMap<_, _> = states.into_iter().map(|s| (s.run_id.clone(), s)).collect();
    let mut before_bytes = 0;
    let mut after_bytes = 0;
    let frames = 240;
    for round in 0..frames {
        hook(&state, &runs[round % runs.len()], round).await;
        // The pre-delta publisher serialized this complete envelope each time.
        let mut baseline =
            serde_json::to_value(FrontendEventEnvelope::push(state.live_worker_board_snapshot())).unwrap();
        baseline["payload"].as_object_mut().unwrap().remove("sequence");
        before_bytes += serde_json::to_vec(&baseline).unwrap().len() + 1;
        tokio::time::advance(LIVE_WORKER_BROADCAST_INTERVAL).await;
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        after_bytes += line.len();
        let env: FrontendEventEnvelope = serde_json::from_str(&line).unwrap();
        let FrontendEvent::WorkerLiveStatesDelta { update } = env.payload else {
            panic!("delta")
        };
        assert_eq!(update.base_sequence, last_sequence);
        assert_eq!(update.sequence, last_sequence + 1);
        last_sequence = update.sequence;
        for id in update.removals {
            model.remove(&id);
        }
        for row in update.upserts {
            model.insert(row.run_id.clone(), row);
        }
    }
    let (expected, _, _) = snapshot_parts(&state);
    assert_eq!(model, expected.into_iter().map(|s| (s.run_id.clone(), s)).collect());
    eprintln!(
        "worker traffic: workers={WORKERS}, simulated_seconds=60, frames={frames}, initial_snapshot_bytes={initial_bytes}, before_bytes_per_minute={before_bytes}, after_bytes_per_minute={after_bytes}"
    );
    assert!(
        after_bytes * 10 < before_bytes,
        "single-worker updates must avoid whole-board traffic"
    );
    guard.abort();
    drop(write);
    connection.abort();
    assert!(connection.await.unwrap_err().is_cancelled());
}
