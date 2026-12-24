//! Replays of one thread per request: it resolves once its work is filed.
use super::*;
use boss_protocol::CoordinatorThreadStatus as Status;

/// The conversation so far, and the replay clock.
struct Session {
    items: Vec<CoordinatorChatItem>,
    snapshot: AttributionSnapshot,
    now: i64,
}

/// One coordinator conversation replayed turn by turn, as the engine sees it.
struct Chat {
    _dir: tempfile::TempDir,
    db: WorkDb,
    product: Product,
    reconciler: Reconciler,
    session: Session,
}

impl Chat {
    fn new() -> Self {
        let (dir, db, product) = fixture();
        let mut reconciler = Reconciler::default();
        reconciler.set_topic_grouping(true);
        reconciler.set_resolve_on_filing(true);
        Self {
            _dir: dir,
            db,
            product,
            reconciler,
            session: Session {
                items: Vec::new(),
                snapshot: AttributionSnapshot::default(),
                now: 1_000,
            },
        }
    }

    fn chore(&self, name: &str) -> Task {
        chore(&self.db, &self.product, name)
    }

    /// Add an owner turn and the coordinator's reply. Returns the turn id.
    fn say(&mut self, owner: &str, reply: &str) -> String {
        self.turn(CoordinatorChatMessageRole::Operator, TurnKind::Operator, owner, reply)
    }

    fn turn(&mut self, role: CoordinatorChatMessageRole, kind: TurnKind, first: &str, reply: &str) -> String {
        let n = self.session.snapshot.turns.len() + 1;
        let ids = [format!("prompt-{n}"), format!("reply-{n}")];
        for (i, (role, text)) in [(role, first), (CoordinatorChatMessageRole::Coordinator, reply)]
            .into_iter()
            .enumerate()
        {
            let seq = self.session.items.len() as u64 + 1;
            self.session.items.push(CoordinatorChatItem {
                id: ids[i].clone(),
                seq,
                updated_seq: seq,
                ts_ms: 100 * seq,
                kind: CoordinatorChatItemKind::Message(
                    CoordinatorChatMessageItem::builder().role(role).text(text).build(),
                ),
            });
        }
        self.session.snapshot.turns.push(
            TurnSpan::builder()
                .turn_id(&ids[0])
                .item_ids(ids.to_vec())
                .kind(kind)
                .completed(true)
                .origin(Origin::Human)
                .build(),
        );
        ids[0].clone()
    }

    /// The coordinator filed `task` in `turn`.
    fn file(&mut self, turn: &str, task: &Task) {
        self.record_filing(turn, task, false);
    }

    fn record_filing(&mut self, turn: &str, task: &Task, started: bool) {
        self.db
            .record_coordinator_thread_rpcs(
                "chat",
                &[CoordinatorThreadRpc {
                    turn_id: turn.into(),
                    target_id: task.id.clone(),
                    operation: "task".into(),
                    started,
                }],
            )
            .unwrap();
        self.session.snapshot.root_executions.push(
            RootExecution::builder()
                .item_id(format!("tool-{}", task.id))
                .tool_call_id(format!("tool-{}", task.id))
                .turn_id(turn)
                .input(r#"{"command":"boss chore create"}"#)
                .output(&task.id)
                .build(),
        );
    }

    fn launch_agent(&mut self, turn: &str) {
        self.session.snapshot.subagents.push(
            SubagentSnapshot::builder()
                .item_id("agent")
                .session_id("child")
                .name("Investigate cache")
                .launch_mode(LaunchMode::Background)
                .status(AgentStatus::Running)
                .launch_turn_id(turn)
                .build(),
        );
    }

    fn complete_agent_natively(&mut self) {
        self.session.snapshot.subagents[0].status = AgentStatus::Completed;
        let seq = self.session.items.len() as u64 + 1;
        let ended = u64::try_from(self.session.now).unwrap() + 5_000;
        self.session.items.push(CoordinatorChatItem {
            id: "agent".into(),
            seq,
            updated_seq: seq,
            ts_ms: ended,
            kind: CoordinatorChatItemKind::Agent(
                CoordinatorChatAgentItem::builder()
                    .session_id("child")
                    .name("Investigate cache")
                    .launch_mode(LaunchMode::Background)
                    .status(AgentStatus::Completed)
                    .ended_ts_ms(ended)
                    .build(),
            ),
        });
    }

    /// The agent finishes and the coordinator reports its result.
    fn report_agent(&mut self) {
        self.session.snapshot.subagents[0].status = AgentStatus::Completed;
        self.turn(
            CoordinatorChatMessageRole::Peer,
            TurnKind::Operator,
            "Agent child finished",
            "The cache is cold on every start.",
        );
        let span = self.session.snapshot.turns.last_mut().unwrap();
        span.origin = Some(Origin::TaskNotification);
        span.origin_detail = Some("child".into());
    }

    fn archive(&self) -> Vec<ImportedHistoryTurn> {
        let turns = build_archived_turns_with_redaction("gen:chat", &self.session.items, |item| Ok(Some(item.clone())))
            .unwrap();
        persist(&self.db, "chat", &self.product, &turns);
        turns
    }

    /// The owner sent the newest turn from inside `thread`.
    fn sent_in(&self, thread: &str) {
        let turn = self.archive().pop().unwrap();
        self.db
            .tag_coordinator_thread_turn(thread, &turn.turn_uid, "owner_reply", self.session.now)
            .unwrap();
    }

    fn pass(&mut self) -> Changes {
        let turns = self.archive();
        self.session.now += 1_000;
        self.reconciler
            .reconcile(&self.db, "chat", &self.session.snapshot, &turns, self.session.now, true)
            .unwrap()
    }

    fn active(&self) -> Vec<Thread> {
        self.db
            .list_coordinator_threads(Some(&self.product.id), false, None, 50)
            .unwrap()
    }

    fn closed(&self) -> Vec<Thread> {
        self.db
            .list_coordinator_threads(Some(&self.product.id), true, None, 50)
            .unwrap()
    }

    fn history_len(&self, thread: &str) -> usize {
        self.db
            .fetch_coordinator_thread_history_page(None, None, Some(thread), 50)
            .unwrap()
            .items
            .len()
    }

    /// Open a discussion thread, as the follow-up classifier does.
    fn discussion(&self, turn_index: usize) -> Thread {
        let turns = self.archive();
        let seed = Thread::builder()
            .id("thr_request")
            .primary_product_id(&self.product.id)
            .title("Upload retries")
            .creation_trigger(Trigger::Followup)
            .created_at(self.session.now)
            .updated_at(self.session.now)
            .last_activity_at(self.session.now)
            .build();
        let saved = self
            .db
            .reconcile_coordinator_thread(&seed, &[turns[turn_index].turn_uid.clone()], "utility_followup", false)
            .unwrap();
        self.db
            .track_coordinator_threads(std::slice::from_ref(&saved.id))
            .unwrap();
        saved
    }
}

#[test]
fn a_request_filed_in_the_same_turn_is_resolved_and_never_listed() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it.");
    chat.file(&turn, &task);
    let changes = chat.pass();

    assert!(chat.active().is_empty());
    let closed = chat.closed();
    assert_eq!(closed.len(), 1, "{closed:?}");
    assert_eq!(closed[0].status, Status::Resolved);
    assert_eq!(closed[0].title, "retry to uploads");
    assert_eq!(closed[0].title_source, "topic");
    assert!(closed[0].links.iter().any(|l| l.target_id == task.id));
    // Nothing published to the app shows it as open.
    assert!(!changes.threads.is_empty());
    assert!(changes.threads.iter().all(|t| t.status == Status::Resolved));
}

#[test]
fn a_later_question_reopens_the_same_thread_with_its_history() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it.");
    chat.file(&turn, &task);
    chat.pass();
    let filed = chat.closed().remove(0);

    chat.say(&format!("How many attempts will {} make?", task.id), "Three.");
    chat.pass();

    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0].id, filed.id);
    assert_eq!(chat.history_len(&filed.id), 4);
    // The old filing is settled, so a later pass leaves the discussion open.
    chat.pass();
    assert_eq!(chat.active().len(), 1);
}

#[test]
fn a_discussion_followed_by_filing_is_listed_then_resolved() {
    let mut chat = Chat::new();
    chat.say("Uploads are flaky", "Exponential backoff or a fixed delay?");
    chat.pass();
    let thread = chat.discussion(0);
    chat.pass();
    assert_eq!(chat.active().len(), 1);

    let task = chat.chore("Retry uploads");
    let turn = chat.say("Exponential. File it", "Filed it.");
    chat.sent_in(&thread.id);
    chat.file(&turn, &task);
    chat.pass();

    assert!(chat.active().is_empty());
    let closed = chat.closed();
    assert_eq!(closed.len(), 1, "{closed:?}");
    assert_eq!(closed[0].id, thread.id);
    assert!(closed[0].links.iter().any(|l| l.target_id == task.id));
    assert_eq!(chat.history_len(&thread.id), 4);
}

#[test]
fn a_filing_waits_for_the_background_agent_to_report() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say(
        "File a retry and check why the cache is slow",
        "Filed; an agent is checking.",
    );
    chat.file(&turn, &task);
    chat.launch_agent(&turn);
    chat.pass();
    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");

    chat.report_agent();
    chat.pass();

    assert!(chat.active().is_empty(), "{:?}", chat.active());
    assert!(chat.closed().iter().any(|t| t.id == active[0].id));
}

#[test]
fn a_filing_waits_for_an_unanswered_coordinator_question() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it. Should downloads retry too?");
    chat.file(&turn, &task);
    chat.pass();
    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");
    assert!(active[0].awaiting_owner_reply);

    chat.say("No, leave downloads alone", "Understood.");
    chat.sent_in(&active[0].id);
    chat.pass();

    assert!(chat.active().is_empty(), "{:?}", chat.active());
    assert_eq!(chat.history_len(&active[0].id), 4);
}

#[test]
fn a_background_agent_thread_is_named_from_the_owners_words() {
    let mut chat = Chat::new();
    let turn = chat.say(
        "Look into NativeLink worker rollout: skip only when a newer build is healthy",
        "Starting an agent.",
    );
    chat.launch_agent(&turn);
    chat.pass();
    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0].title, "NativeLink worker rollout");
    assert_eq!(active[0].title_source, "topic");
}

#[test]
fn a_thread_falls_back_to_the_full_work_item_name() {
    let mut chat = Chat::new();
    let task = chat.chore("NativeLink worker rollout: skip only when a newer build is healthy");
    let turn = chat.say("ok", "Filed it. Should downloads retry too?");
    chat.file(&turn, &task);
    chat.pass();
    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(
        active[0].title,
        "NativeLink worker rollout: skip only when a newer build is healthy"
    );
    assert_eq!(active[0].title_source, "work_item");
    assert!(active[0].title.chars().count() > 48);
}

#[test]
fn a_batch_filing_shares_one_resolved_thread() {
    let mut chat = Chat::new();
    let first = chat.chore("Prune stale cache");
    let second = chat.chore("Drop old blobs");
    let turn = chat.say("File two cleanup chores", "Filed both.");
    chat.file(&turn, &first);
    chat.file(&turn, &second);
    chat.pass();

    assert!(chat.active().is_empty());
    let closed = chat.closed();
    assert_eq!(closed.len(), 1, "{closed:?}");
    for task in [&first, &second] {
        assert!(closed[0].links.iter().any(|l| l.target_id == task.id));
    }
}

#[test]
fn a_quick_question_alone_lists_nothing() {
    let mut chat = Chat::new();
    chat.say("What does the engine do on startup?", "It loads state.");
    chat.pass();
    chat.say("Thanks", "Any time.");
    chat.pass();
    assert!(chat.active().is_empty());
    assert!(chat.closed().is_empty());
}

#[test]
fn completing_a_filed_item_leaves_its_thread_resolved() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it.");
    chat.file(&turn, &task);
    chat.pass();
    let filed = chat.closed().remove(0);

    for status in ["active", "in_review", "done"] {
        chat.db
            .update_work_item(&task.id, WorkItemPatch::builder().status(status).build())
            .unwrap();
        reconcile_work_with_notice_policy(&chat.db, std::slice::from_ref(&task.id), chat.session.now, true, true)
            .unwrap();
        chat.pass();
        assert!(chat.active().is_empty(), "{status}: {:?}", chat.active());
    }
    assert!(chat.closed().iter().any(|t| t.id == filed.id));
    // The completion notice is still queued for the thread's history.
    let notices = chat.db.pending_coordinator_thread_notices().unwrap();
    assert!(notices.iter().any(|n| n.thread_ids.contains(&filed.id)), "{notices:?}");
}

#[test]
fn existing_threads_held_only_by_work_are_resolved_and_keep_their_history() {
    let mut chat = Chat::new();
    chat.reconciler.set_resolve_on_filing(false);
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Start the upload retry", "Started.");
    chat.record_filing(&turn, &task, true);
    chat.pass();
    let held = chat.active();
    assert_eq!(held.len(), 1, "{held:?}");
    let history = chat.history_len(&held[0].id);

    chat.reconciler.set_resolve_on_filing(true);
    chat.pass();

    assert!(chat.active().is_empty(), "{:?}", chat.active());
    let closed = chat.closed();
    assert_eq!(closed[0].id, held[0].id);
    assert_eq!(closed[0].links, held[0].links);
    assert_eq!(chat.history_len(&held[0].id), history);
}

#[test]
fn reopening_a_thread_about_a_done_item_stays_active() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it.");
    chat.file(&turn, &task);
    chat.pass();
    let filed = chat.closed().remove(0);
    chat.db
        .update_work_item(&task.id, WorkItemPatch::builder().status("done").build())
        .unwrap();

    chat.say(&format!("How many attempts will {} make?", task.id), "Three.");
    chat.pass();
    reconcile_work_with_notice_policy(&chat.db, std::slice::from_ref(&task.id), chat.session.now, true, true).unwrap();
    chat.pass();

    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0].id, filed.id);
    assert_eq!(active[0].status, Status::Active);
}

#[test]
fn native_agent_completion_does_not_resolve_before_the_report_turn() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say(
        "File a retry and check why the cache is slow",
        "Filed; an agent is checking.",
    );
    chat.file(&turn, &task);
    chat.launch_agent(&turn);
    chat.pass();
    let id = chat.active()[0].id.clone();
    chat.complete_agent_natively();
    chat.pass();
    reconcile_completed_agents(&chat.db, Some("chat")).unwrap();
    chat.db.settle_coordinator_threads(chat.session.now).unwrap();

    let thread = chat.db.get_coordinator_thread(&id).unwrap().unwrap();
    assert_eq!(thread.status, Status::Active, "{thread:?}");
    assert!(chat.active().iter().any(|t| t.id == id), "{:?}", chat.active());
}

#[test]
fn existing_work_held_thread_with_a_pending_question_stays_open() {
    let mut chat = Chat::new();
    chat.reconciler.set_resolve_on_filing(false);
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Start the upload retry", "Started. Should downloads retry too?");
    chat.record_filing(&turn, &task, true);
    chat.pass();
    let held = chat.active();
    assert_eq!(held.len(), 1, "{held:?}");

    chat.reconciler.set_resolve_on_filing(true);
    chat.pass();

    let active = chat.active();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0].id, held[0].id);
    assert_eq!(active[0].status, Status::Active);
}

#[test]
fn existing_discussion_of_a_filed_item_stays_open_on_conversion() {
    let mut chat = Chat::new();
    chat.reconciler.set_resolve_on_filing(false);
    let task = chat.chore("Retry uploads");
    let turn = chat.say("File a retry", "Filed it.");
    chat.file(&turn, &task);
    chat.pass();
    let turns = chat.archive();
    let seed = Thread::builder()
        .id(format!("thr_followup_{}", turns[0].turn_uid))
        .primary_product_id(&chat.product.id)
        .title("Upload retries")
        .creation_trigger(Trigger::Followup)
        .created_at(chat.session.now)
        .updated_at(chat.session.now)
        .last_activity_at(chat.session.now)
        .build();
    let saved = chat
        .db
        .reconcile_coordinator_thread(&seed, &[turns[0].turn_uid.clone()], "utility_followup", false)
        .unwrap();

    chat.reconciler.set_resolve_on_filing(true);
    chat.pass();

    let active = chat.active();
    assert!(
        active.iter().any(|t| t.id == saved.id && t.status == Status::Active),
        "{active:?}"
    );
}

#[test]
fn a_question_before_trailing_prose_holds_the_thread() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say(
        "Add a retry to uploads",
        "Filed it. Should downloads retry too?\n\nI will watch CI.",
    );
    chat.file(&turn, &task);
    chat.pass();
    assert_eq!(chat.active().len(), 1, "{:?}", chat.active());
}

#[test]
fn a_bare_thanks_for_one_item_does_not_reopen_its_thread() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it.");
    chat.file(&turn, &task);
    chat.pass();
    let filed = chat.closed().remove(0);

    chat.say(&format!("Thanks, saw {} merged", task.id), "You're welcome.");
    chat.pass();

    assert!(chat.active().is_empty(), "{:?}", chat.active());
    assert_eq!(
        chat.db.get_coordinator_thread(&filed.id).unwrap().unwrap().status,
        Status::Resolved
    );
}

#[test]
fn filing_does_not_attach_new_work_to_a_closed_thread() {
    let mut chat = Chat::new();
    let first = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it.");
    chat.file(&turn, &first);
    chat.pass();
    let closed = chat.closed().remove(0);
    chat.db
        .set_coordinator_thread_closed(&closed.id, true, chat.session.now)
        .unwrap();

    let second = chat.chore("Drop old blobs");
    let turn = chat.say(&format!("Also clean blobs next to {}", first.id), "Filed it.");
    chat.file(&turn, &second);
    chat.pass();

    let closed = chat.db.get_coordinator_thread(&closed.id).unwrap().unwrap();
    assert!(!closed.links.iter().any(|l| l.target_id == second.id), "{closed:?}");
    assert!(
        chat.closed()
            .iter()
            .any(|t| t.id != closed.id && t.links.iter().any(|l| l.target_id == second.id)),
        "{:?}",
        chat.closed()
    );
}

#[test]
fn an_owner_reply_clears_waiting_before_its_span_completes() {
    let mut chat = Chat::new();
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Filed it. Should downloads retry too?");
    chat.file(&turn, &task);
    chat.pass();
    let thread = chat.active().remove(0);
    assert!(thread.awaiting_owner_reply);

    // The owner answers in a turn that is still running. The waiting glyph
    // clears now, but the filing must not settle until the turn ends.
    chat.say("Yes, include downloads", "");
    chat.session.snapshot.turns.last_mut().unwrap().completed = false;
    chat.sent_in(&thread.id);
    chat.pass();

    let thread = chat.db.get_coordinator_thread(&thread.id).unwrap().unwrap();
    assert!(!thread.awaiting_owner_reply, "{thread:?}");
    assert_eq!(thread.status, Status::Active, "{thread:?}");
}

#[test]
fn waiting_state_works_with_per_request_filing_resolution_off() {
    let mut chat = Chat::new();
    chat.reconciler.set_resolve_on_filing(false);
    let task = chat.chore("Retry uploads");
    let turn = chat.say("Add a retry to uploads", "Started. Should downloads retry too?");
    chat.record_filing(&turn, &task, true);
    chat.pass();
    let thread = chat.active().remove(0);
    assert!(thread.awaiting_owner_reply, "{thread:?}");

    chat.say("No, leave downloads alone", "Understood.");
    chat.sent_in(&thread.id);
    chat.pass();

    let thread = chat.db.get_coordinator_thread(&thread.id).unwrap().unwrap();
    assert!(!thread.awaiting_owner_reply, "{thread:?}");
}
