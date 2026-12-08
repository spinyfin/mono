use super::*;

impl Harness {
    fn boundary_gate(&self, name: &str) {
        std::fs::write(self.dir.path().join(format!("script.jsonl.{name}")), "continue").unwrap();
    }

    async fn boundary_phase(&self, phase: &str) -> u64 {
        tokio::time::timeout(STEP_TIMEOUT, async {
            loop {
                let journal = std::fs::read_to_string(self.generation.wire_path()).unwrap();
                if let Some(seq) = journal.lines().find_map(|line| {
                    let record: WireRecord = serde_json::from_str(line).ok()?;
                    let frame: Value = serde_json::from_str(&record.line).ok()?;
                    (frame["method"] == "_test/phase" && frame["params"]["value"] == phase).then_some(record.seq)
                }) {
                    return seq;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("adapter never reached {phase}"))
    }
}

#[tokio::test]
async fn duplicate_transcript_notifications_at_end_turn_leave_chat_idle_and_deliver_queue() {
    let harness = Harness::start_child(&[], &[], "BOSS_TURN_BOUNDARY_AGENT").await;
    harness.establish_session().await;
    let service = harness.start_service().await;
    wait_live(&service).await;

    service
        .send_operator_message("initial".into(), "initial".into())
        .await
        .unwrap();
    harness.boundary_phase("initial-output").await;
    wait_fetch(&service, "initial turn", |f| {
        f.state.phase == CoordinatorChatConnectionPhase::Working
    })
    .await;
    service
        .send_operator_message("queued at boundary".into(), "queued".into())
        .await
        .unwrap();
    assert_eq!(service.activity_snapshot().await.unwrap().queued_prompts, 1);
    harness.boundary_gate("end");
    let duplicate_seq = harness.boundary_phase("duplicates-replayed").await;

    // The pane must be idle while the SDK stays open and its session-wide
    // state remains running. No idle/result is invented for the duplicate.
    let idle = wait_fetch(&service, "idle after duplicate transcript-only notifications", |f| {
        f.state.last_seq >= duplicate_seq
            && turns_ended(f) == 2
            && f.state.phase == CoordinatorChatConnectionPhase::Idle
    })
    .await;
    assert!(
        messages(&idle, CoordinatorChatMessageRole::Coordinator)
            .iter()
            .any(|m| m.text.contains("Received: queued at boundary"))
    );
    service
        .send_operator_message("after duplicate".into(), "after".into())
        .await
        .unwrap();
    wait_fetch(&service, "message after duplicate delivered", |f| turns_ended(f) == 3).await;

    // Actual autonomous work still holds the queue until its own result.
    harness.boundary_gate("autonomous");
    harness.boundary_phase("autonomous-requested").await;
    wait_fetch(&service, "real autonomous request", |f| {
        f.state.phase == CoordinatorChatConnectionPhase::Working
    })
    .await;
    harness.boundary_gate("output");
    harness.boundary_phase("autonomous-open").await;
    service
        .send_operator_message("queued during work".into(), "during".into())
        .await
        .unwrap();
    assert_eq!(service.activity_snapshot().await.unwrap().queued_prompts, 1);
    harness.boundary_gate("finish");
    let done = wait_fetch(&service, "autonomous result releases queue", |f| {
        turns_ended(f) == 5 && f.state.phase == CoordinatorChatConnectionPhase::Idle
    })
    .await;
    assert!(
        messages(&done, CoordinatorChatMessageRole::Coordinator)
            .iter()
            .any(|m| m.text.contains("Received: queued during work"))
    );
    assert_eq!(service.activity_snapshot().await.unwrap().queued_prompts, 0);
    service.shutdown().await;
}
