use super::*;
use boss_engine_coordinator_chat::{ConversationReducer, CredentialRedactor, Direction, WireRecord, replay_records};
use serde_json::{Value, json};

struct NativeChat {
    reducer: ConversationReducer,
    journal: Vec<WireRecord>,
    reconciler: Reconciler,
}

impl NativeChat {
    fn new() -> Self {
        let mut chat = Self {
            reducer: ConversationReducer::new(CredentialRedactor::none()),
            journal: Vec::new(),
            reconciler: Reconciler::default(),
        };
        for (id, method, result) in [
            (
                1,
                "initialize",
                json!({"protocolVersion":1,"agentInfo":{"name":"codex-acp","version":"2.14.1"}}),
            ),
            (2, "session/new", json!({"sessionId":"root"})),
        ] {
            chat.record(
                Direction::ToAgent,
                json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}}),
            );
            chat.record(Direction::FromAgent, json!({"jsonrpc":"2.0","id":id,"result":result}));
        }
        chat
    }

    fn record(&mut self, dir: Direction, value: Value) {
        let seq = self.journal.len() as u64 + 1;
        let record = WireRecord {
            seq,
            ts_ms: 1000 + seq,
            dir,
            line: value.to_string(),
            invalid: None,
        };
        self.reducer.apply_record(&record);
        self.journal.push(record);
    }

    fn update(&mut self, update: Value) {
        self.record(
            Direction::FromAgent,
            json!({"jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":"root","update":update}}),
        );
    }

    fn launch(&mut self, children: &[(&str, &str)]) {
        let id = self.journal.len() as u64 + 10;
        self.record(
            Direction::ToAgent,
            json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
            "params":{"sessionId":"root","prompt":[{"type":"text","text":"Research in the background"}]}}),
        );
        for (session, name) in children {
            // The patched Codex adapter emits this for asynchronous fork_turns=none
            // launches and gives resumed turns a distinct subagentSessionId.
            self.update(json!({"sessionUpdate":"subagent_spawned","subagentSessionId":session,
                "name":name,"launchMode":"background"}));
        }
        self.record(
            Direction::FromAgent,
            json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}}),
        );
        assert_eq!(self.reducer.state().phase, CoordinatorChatConnectionPhase::Idle);
    }

    fn complete(&mut self, session: &str) {
        // CodexSubagentEventRouter.finish emits this to the parent independently
        // of a parent prompt response or a session_message.
        self.update(json!({"sessionUpdate":"subagent_state_update","subagentSessionId":session,"state":"completed"}));
    }

    fn archive(&mut self, db: &WorkDb, product: &Product, enabled: bool) -> Vec<Thread> {
        let history =
            build_archived_turns_with_redaction("gen:native", self.reducer.items(), |i| Ok(Some(i.clone()))).unwrap();
        persist(db, "native", product, &history);
        self.reconciler
            .reconcile(db, "native", &self.reducer.attribution_snapshot(), &history, 3000, true)
            .unwrap();
        if enabled {
            reconcile_completed_agents(db, Some("native")).unwrap();
        }
        db.list_coordinator_threads(Some(&product.id), false, None, 100)
            .unwrap()
    }

    fn replay(&mut self) {
        let replayed = replay_records(&self.journal, CredentialRedactor::none());
        assert_eq!(replayed.attribution_snapshot(), self.reducer.attribution_snapshot());
        self.reducer = ConversationReducer::from_snapshot(replayed.snapshot(), CredentialRedactor::none()).unwrap();
        self.reconciler = Reconciler::default();
    }
}

fn linked<'a>(threads: &'a [Thread], session: &str) -> &'a Thread {
    threads
        .iter()
        .find(|t| t.links.contains(&subagent_link("native", session)))
        .unwrap()
}

fn capture(name: &str, threads: &[Thread]) {
    if let Some(dir) = std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR") {
        std::fs::write(
            std::path::Path::new(&dir).join(format!("{name}.json")),
            serde_json::to_vec_pretty(threads).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn native_completion_still_reports_a_subagent_only_thread_when_per_request() {
    let (_dir, db, product) = fixture();
    let mut chat = NativeChat::new();
    chat.reconciler.set_resolve_on_filing(true);
    chat.launch(&[("git", "Git owner")]);
    chat.complete("git");
    let threads = chat.archive(&db, &product, true);
    assert_eq!(linked(&threads, "git").status, CoordinatorThreadStatus::Reported);
    assert_eq!(linked(&threads, "git").status_line, "Result reported in chat");
}

#[test]
fn idle_native_completion_reports_each_generation_and_repairs_durable_rows() {
    let (_dir, db, product) = fixture();
    let mut chat = NativeChat::new();
    for (id, name) in [
        ("git", "Git owner"),
        ("design", "Design gate"),
        ("design:generation:2", "Design gate"),
        ("queue", "Queue"),
    ] {
        chat.launch(&[(id, name)]);
    }
    let running = chat.archive(&db, &product, false);
    assert!(running.iter().all(|t| t.status == CoordinatorThreadStatus::Active));
    capture("before-running", &running);
    capture("after-running", &chat.archive(&db, &product, true));
    chat.complete("design:generation:2");
    chat.complete("git");
    let before = chat.archive(&db, &product, false);
    // First divergence: the child row is completed, but the Threads pane's
    // persisted row stays active after the actual terminal notification.
    assert_eq!(linked(&before, "git").status, CoordinatorThreadStatus::Active);
    assert_eq!(
        chat.reducer
            .attribution_snapshot()
            .subagents
            .iter()
            .find(|a| a.session_id == "git")
            .unwrap()
            .status,
        AgentStatus::Completed
    );
    capture("before-mixed", &before);
    let mixed = chat.archive(&db, &product, true);
    assert_eq!(linked(&mixed, "git").status, CoordinatorThreadStatus::Reported);
    assert_eq!(
        linked(&mixed, "design:generation:2").status,
        CoordinatorThreadStatus::Reported
    );
    assert_eq!(linked(&mixed, "design").status, CoordinatorThreadStatus::Active);
    assert_eq!(linked(&mixed, "queue").status, CoordinatorThreadStatus::Active);
    capture("after-mixed", &mixed);
    let reported = linked(&mixed, "git").reported_at.unwrap();
    db.mark_coordinator_threads_seen(Some(&linked(&mixed, "git").id), None, reported)
        .unwrap();
    chat.complete("git");
    chat.complete("design");
    chat.complete("queue");
    let before = chat.archive(&db, &product, false);
    capture("before-completed", &before);
    // Startup repair needs only the already persisted evidence, no live parent.
    assert!(!reconcile_completed_agents(&db, None).unwrap().is_empty());
    let completed = chat.archive(&db, &product, true);
    assert!(completed.iter().all(|t| t.status == CoordinatorThreadStatus::Reported));
    assert_eq!(linked(&completed, "git").reported_at, Some(reported));
    assert_eq!(linked(&completed, "git").last_seen_at, Some(reported));
    capture("after-completed", &completed);
    chat.replay();
    assert_eq!(chat.archive(&db, &product, true), completed);
    assert!(reconcile_completed_agents(&db, None).unwrap().is_empty());
    // Capture the same final journal with the old behavior from a fresh DB;
    // earlier enabled passes must not leak repaired rows into the before image.
    let (_legacy_dir, legacy_db, legacy_product) = fixture();
    chat.reconciler = Reconciler::default();
    let legacy = chat.archive(&legacy_db, &legacy_product, false);
    assert!(legacy.iter().all(|t| t.status == CoordinatorThreadStatus::Active));
    capture("before-completed", &legacy);
}

#[test]
fn exact_generations_live_siblings_unknown_evidence_and_manual_closure_are_preserved() {
    let (_dir, db, product) = fixture();
    let mut chat = NativeChat::new();
    chat.launch(&[("queue", "Queue")]);
    chat.complete("queue");
    chat.archive(&db, &product, true);
    chat.launch(&[("queue:generation:2", "Queue"), ("sibling", "Queue")]);
    chat.complete("queue"); // late duplicate from the old generation
    let live = chat.archive(&db, &product, true);
    assert_eq!(
        linked(&live, "queue:generation:2").status,
        CoordinatorThreadStatus::Active
    );
    chat.complete("queue:generation:2");
    let live = chat.archive(&db, &product, true);
    assert_eq!(linked(&live, "sibling").status, CoordinatorThreadStatus::Active);
    chat.complete("sibling");
    let done = chat.archive(&db, &product, true);
    assert_eq!(
        linked(&done, "queue:generation:2").status,
        CoordinatorThreadStatus::Reported
    );
    chat.launch(&[("queue:generation:3", "Queue")]);
    let live = chat.archive(&db, &product, true);
    let id = linked(&live, "queue:generation:3").id.clone();
    db.set_coordinator_thread_closed(&id, true, 2000).unwrap();
    chat.complete("queue:generation:3");
    chat.archive(&db, &product, true);
    assert_eq!(
        db.get_coordinator_thread(&id).unwrap().unwrap().status,
        CoordinatorThreadStatus::Closed
    );
    chat.replay();
    chat.archive(&db, &product, true);
    assert_eq!(
        db.get_coordinator_thread(&id).unwrap().unwrap().status,
        CoordinatorThreadStatus::Closed
    );
    let mut seed = linked(&done, "queue").clone();
    seed.id = "missing-evidence".into();
    seed.status = CoordinatorThreadStatus::Active;
    seed.reported_at = None;
    seed.links.push(subagent_link("native", "unknown"));
    db.save_coordinator_thread(&seed).unwrap();
    assert!(reconcile_completed_agents(&db, None).unwrap().is_empty());
    assert_eq!(
        db.get_coordinator_thread(&seed.id).unwrap().unwrap().status,
        CoordinatorThreadStatus::Active
    );
}
