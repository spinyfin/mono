//! One conversation topic stays in one thread, whichever of the conversation,
//! its background agent and its work item is recorded first.
use super::*;

/// What the follow-up classifier stores when it promotes `turns` into a thread.
fn promote(db: &WorkDb, p: &Product, title: &str, turns: &[&ImportedHistoryTurn], work: &[&Task]) -> Thread {
    let last = turns.last().unwrap();
    let mut seed = Thread::builder()
        .id(format!("thr_followup_{}", last.turn_uid))
        .primary_product_id(&p.id)
        .product_source("ambient_selection")
        .title(title)
        .title_source("utility_refined")
        .creation_trigger(Trigger::Followup)
        .created_at(turns[0].started_at_ms as i64)
        .updated_at(last.started_at_ms as i64)
        .last_activity_at(last.started_at_ms as i64)
        .build();
    seed.links = work.iter().map(|task| work_item_link(&task.id)).collect();
    let uids = turns.iter().map(|turn| turn.turn_uid.clone()).collect::<Vec<_>>();
    db.reconcile_coordinator_thread(&seed, &uids, "utility_followup", false)
        .unwrap()
}

fn agent(name: &str) -> SubagentSnapshot {
    SubagentSnapshot::builder()
        .item_id(format!("agent-{name}"))
        .session_id(format!("session-{name}"))
        .name(name)
        .launch_mode(LaunchMode::Background)
        .status(AgentStatus::Running)
        .launch_turn_id("prompt-1")
        .build()
}

fn open_threads(db: &WorkDb, p: &Product) -> Vec<Thread> {
    db.list_coordinator_threads(&p.id, false, None, 50).unwrap()
}

fn only_thread(db: &WorkDb, p: &Product) -> Thread {
    let mut threads = open_threads(db, p);
    assert_eq!(threads.len(), 1, "{threads:#?}");
    threads.remove(0)
}

fn holds(db: &WorkDb, thread: &Thread, turns: &[&ImportedHistoryTurn]) {
    for turn in turns {
        let threads = db.coordinator_turn_threads(&turn.turn_uid).unwrap();
        assert_eq!(
            threads.iter().map(|t| &t.id).collect::<Vec<_>>(),
            [&thread.id],
            "{}",
            turn.turn_uid
        );
    }
}

fn links_to(thread: &Thread, kind: LinkKind, id: &str) -> bool {
    thread
        .links
        .iter()
        .any(|link| link.target_kind == kind && link.target_id == id)
}

const MEASURE: &str = "Measure cache hit rate by output size";

#[test]
fn cache_question_with_the_agent_recorded_first_is_one_thread() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "i'm a bit confused by this", 100);
    let (breakdown, mut snapshot) = history_at(&db, "breakdown", &p, "i wanted the breakdown", 200);
    snapshot.subagents.push(agent(MEASURE));
    let first = reconcile(&db, "breakdown", &snapshot, &breakdown, 210).unwrap();
    let opened = first.threads[0].id.clone();
    assert_eq!(first.threads[0].creation_trigger, Trigger::Subagent);

    // Semantic detection finishes after the agent was recorded.
    promote(&db, &p, "Cache hit rate", &[&ask[0], &breakdown[0]], &[]);
    let combined = combine_duplicate_threads(&db, 220).unwrap();
    assert_eq!(combined.removed, [opened]);

    let thread = only_thread(&db, &p);
    assert_eq!(thread.title, "Cache hit rate");
    assert_eq!(thread.status_line, format!("Agent running · {MEASURE}"));
    assert!(links_to(
        &thread,
        LinkKind::Subagent,
        &format!("breakdown:session-{MEASURE}")
    ));
    holds(&db, &thread, &[&ask[0], &breakdown[0]]);

    // Replaying the launch after a restart must not open the agent's thread again.
    reconcile(&db, "breakdown", &snapshot, &breakdown, 230).unwrap();
    assert_eq!(only_thread(&db, &p).id, thread.id);
}

#[test]
fn cache_question_with_the_conversation_recorded_first_is_one_thread() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "i'm a bit confused by this", 100);
    let (breakdown, mut snapshot) = history_at(&db, "breakdown", &p, "i wanted the breakdown", 200);
    let conversation = promote(&db, &p, "Cache hit rate", &[&ask[0], &breakdown[0]], &[]);
    snapshot.subagents.push(agent(MEASURE));
    reconcile(&db, "breakdown", &snapshot, &breakdown, 210).unwrap();

    let thread = only_thread(&db, &p);
    assert_eq!(thread.id, conversation.id);
    assert_eq!(thread.status_line, format!("Agent running · {MEASURE}"));
    holds(&db, &thread, &[&ask[0], &breakdown[0]]);
}

#[test]
fn an_agent_and_a_filing_of_one_conversation_share_its_thread_and_status() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "Why is the hit rate low?", 100);
    let (fix, mut snapshot) = history_at(&db, "fix", &p, "Measure it, and fix the dashboard", 200);
    promote(&db, &p, "Cache hit rate", &[&ask[0], &fix[0]], &[]);
    let dashboard = chore(&db, &p, "Fix the dashboard");
    snapshot.subagents.push(agent(MEASURE));
    rpc(&db, "fix", &mut snapshot, &dashboard, false, true);
    reconcile(&db, "fix", &snapshot, &fix, 210).unwrap();

    let thread = only_thread(&db, &p);
    assert!(links_to(&thread, LinkKind::WorkItem, &dashboard.id));
    assert_eq!(thread.status_line, format!("Agent running · {MEASURE}"));
}

#[test]
fn a_filing_joins_the_thread_its_own_turns_agent_opened() {
    let (_dir, db, p) = fixture();
    let (turns, mut snapshot) = history(&db, "one", &p, "Measure it, and fix the dashboard");
    let dashboard = chore(&db, &p, "Fix the dashboard");
    snapshot.subagents.push(agent(MEASURE));
    snapshot.turns[0].completed = false;
    reconcile(&db, "one", &snapshot, &turns, 210).unwrap();
    rpc(&db, "one", &mut snapshot, &dashboard, false, true);
    snapshot.turns[0].completed = true;
    reconcile(&db, "one", &snapshot, &turns, 220).unwrap();
    assert!(links_to(&only_thread(&db, &p), LinkKind::WorkItem, &dashboard.id));
}

#[test]
fn skipped_deployment_with_the_work_item_recorded_first_is_one_thread() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "Why was the deployment skipped?", 100);
    let (fix, mut snapshot) = history_at(&db, "fix", &p, "Fix that", 200);
    let rollout = chore(&db, &p, "Worker rollout: skip only when a newer build is healthy");
    rpc(&db, "fix", &mut snapshot, &rollout, true, true);
    let first = reconcile(&db, "fix", &snapshot, &fix, 210).unwrap();
    let opened = first.threads[0].id.clone();
    assert_eq!(opened, format!("thr_work_{}", rollout.id));

    promote(&db, &p, "Skipped deployment", &[&ask[0], &fix[0]], &[]);
    assert_eq!(combine_duplicate_threads(&db, 220).unwrap().removed, [opened]);
    let thread = only_thread(&db, &p);
    assert_eq!(thread.title, "Skipped deployment");
    assert!(links_to(&thread, LinkKind::WorkItem, &rollout.id));
    holds(&db, &thread, &[&ask[0], &fix[0]]);
}

#[test]
fn skipped_deployment_with_the_conversation_recorded_first_is_one_thread() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "Why was the deployment skipped?", 100);
    let (fix, mut snapshot) = history_at(&db, "fix", &p, "Fix that", 200);
    let conversation = promote(&db, &p, "Skipped deployment", &[&ask[0], &fix[0]], &[]);
    let rollout = chore(&db, &p, "Worker rollout: skip only when a newer build is healthy");
    rpc(&db, "fix", &mut snapshot, &rollout, true, true);
    reconcile(&db, "fix", &snapshot, &fix, 210).unwrap();
    let thread = only_thread(&db, &p);
    assert_eq!(thread.id, conversation.id);
    assert!(links_to(&thread, LinkKind::WorkItem, &rollout.id));
}

#[test]
fn threads_already_open_for_one_main_work_item_are_combined() {
    let (_dir, db, p) = fixture();
    let rollout = chore(&db, &p, "Worker rollout");
    let (file, _) = history_at(&db, "file", &p, "File the fix", 100);
    let (ask, _) = history_at(&db, "ask", &p, "Did it land?", 200);
    let (start, _) = history_at(&db, "start", &p, "Start it", 300);
    // Different turns: only the work item shows these are one topic.
    promote(&db, &p, "Skipped deployment", &[&file[0], &ask[0]], &[&rollout]);
    let entity = selectors::entity(&db, &rollout.id).unwrap().unwrap();
    let work = entity.seed(&format!("thr_work_{}", rollout.id), Trigger::WorkItem, 300);
    db.reconcile_coordinator_thread(&work, &[start[0].turn_uid.clone()], "engine_work_item", false)
        .unwrap();
    assert_eq!(open_threads(&db, &p).len(), 2);

    combine_duplicate_threads(&db, 400).unwrap();
    holds(&db, &only_thread(&db, &p), &[&file[0], &ask[0], &start[0]]);
}

#[test]
fn a_changed_subject_keeps_its_own_thread_even_with_a_similar_title() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "Why is the hit rate low?", 100);
    let (more, _) = history_at(&db, "more", &p, "By size, please", 200);
    let conversation = promote(&db, &p, "Thread viewer height", &[&ask[0], &more[0]], &[]);
    let (viewer, mut snapshot) = history_at(&db, "viewer", &p, "make the thread viewer big enough for three", 300);
    snapshot.subagents.push(agent("Thread viewer height"));
    let changes = reconcile(&db, "viewer", &snapshot, &viewer, 310).unwrap();
    assert!(changes.removed.is_empty());
    assert_eq!(open_threads(&db, &p).len(), 2);
    holds(&db, &conversation, &[&ask[0], &more[0]]);
}

#[test]
fn an_item_a_conversation_only_picked_up_later_does_not_combine_threads() {
    let (_dir, db, p) = fixture();
    let rollout = chore(&db, &p, "Worker rollout");
    let (ask, _) = history_at(&db, "ask", &p, "Why is the hit rate low?", 100);
    let (more, _) = history_at(&db, "more", &p, "By size, please", 200);
    let mut conversation = promote(&db, &p, "Cache hit rate", &[&ask[0], &more[0]], &[]);
    let (start, mut snapshot) = history_at(&db, "start", &p, "Start the rollout", 300);
    rpc(&db, "start", &mut snapshot, &rollout, true, true);
    reconcile(&db, "start", &snapshot, &start, 310).unwrap();
    let (mention, _) = history_at(&db, "mention", &p, "Does the rollout matter here?", 400);
    conversation.links = vec![work_item_link(&rollout.id)];
    db.reconcile_coordinator_thread(&conversation, &[mention[0].turn_uid.clone()], "utility_followup", false)
        .unwrap();
    assert!(combine_duplicate_threads(&db, 410).unwrap().removed.is_empty());
    assert_eq!(open_threads(&db, &p).len(), 2);
}

#[test]
fn the_live_pass_reports_what_it_combined_and_counts_every_agent() {
    let (_dir, db, p) = fixture();
    let (ask, _) = history_at(&db, "ask", &p, "Why is the hit rate low?", 100);
    let (more, mut snapshot) = history_at(&db, "more", &p, "By size, please", 200);
    snapshot.subagents.extend([agent("Measure"), agent("Compare")]);
    // Leaves the duplicate an older engine would have left.
    Reconciler::default()
        .reconcile(&db, "more", &snapshot, &more, 210, true)
        .unwrap();
    promote(&db, &p, "Cache hit rate", &[&ask[0], &more[0]], &[]);
    Reconciler::default()
        .reconcile(&db, "more", &snapshot, &more, 220, true)
        .unwrap();
    assert_eq!(open_threads(&db, &p).len(), 2, "grouping is off");

    let changes = reconcile(&db, "more", &snapshot, &more, 230).unwrap();
    let thread = only_thread(&db, &p);
    assert_eq!(changes.removed, ["thr_agent_more_prompt-1"]);
    assert_eq!(changes.threads.iter().map(|t| &t.id).collect::<Vec<_>>(), [&thread.id]);
    assert_eq!(thread.status_line, "2 agents running");
    assert!(changes.tags.iter().all(|tag| tag.thread_ids == [thread.id.clone()]));
}

/// An agent launched from a promoted conversation, then a turn carrying its
/// report that is first seen already complete.
fn report_turn(db: &WorkDb, p: &Product) -> (Thread, Vec<ImportedHistoryTurn>, AttributionSnapshot) {
    let (ask, mut launch) = history_at(db, "one", p, "Why is the hit rate low?", 100);
    let conversation = promote(db, p, "Cache hit rate", &[&ask[0]], &[]);
    launch.subagents.push(agent(MEASURE));
    reconcile(db, "one", &launch, &ask, 110).unwrap();
    let (report, mut snapshot) = history_at(db, "report", p, "Report", 200);
    snapshot.turns[0].kind = TurnKind::Autonomous;
    snapshot.turns[0].origin = Some(Origin::Peer);
    snapshot.turns[0].peer_sender_session_id = Some(format!("session-{MEASURE}"));
    (conversation, report, snapshot)
}

#[test]
fn an_item_filed_on_a_report_turn_joins_the_senders_thread() {
    let (_dir, db, p) = fixture();
    let (conversation, report, mut snapshot) = report_turn(&db, &p);
    let dashboard = chore(&db, &p, "Fix the dashboard");
    rpc(&db, "one", &mut snapshot, &dashboard, false, true);
    reconcile(&db, "one", &snapshot, &report, 210).unwrap();

    let thread = only_thread(&db, &p);
    assert_eq!(thread.id, conversation.id);
    assert!(links_to(&thread, LinkKind::WorkItem, &dashboard.id));
}

#[test]
fn a_kickoff_on_a_report_turn_joins_the_senders_thread() {
    let (_dir, db, p) = fixture();
    let (conversation, report, mut snapshot) = report_turn(&db, &p);
    let dashboard = chore(&db, &p, "Fix the dashboard");
    rpc(&db, "one", &mut snapshot, &dashboard, true, true);
    reconcile(&db, "one", &snapshot, &report, 210).unwrap();

    let thread = only_thread(&db, &p);
    assert_eq!(thread.id, conversation.id);
    assert!(links_to(&thread, LinkKind::WorkItem, &dashboard.id));
    holds(&db, &thread, &[&report[0]]);
}

#[test]
fn an_agent_launched_on_a_report_turn_joins_the_senders_thread() {
    let (_dir, db, p) = fixture();
    let (conversation, report, mut snapshot) = report_turn(&db, &p);
    snapshot.subagents.push(agent("Compare"));
    reconcile(&db, "one", &snapshot, &report, 210).unwrap();

    let thread = only_thread(&db, &p);
    assert_eq!(thread.id, conversation.id);
    assert!(links_to(&thread, LinkKind::Subagent, "one:session-Compare"));
    holds(&db, &thread, &[&report[0]]);
}

#[test]
fn a_queued_item_lets_a_thread_report_only_while_grouping_is_on() {
    for (grouping, expected) in [
        (true, CoordinatorThreadStatus::Reported),
        (false, CoordinatorThreadStatus::Active),
    ] {
        let (_dir, db, p) = fixture();
        db.set_metadata(
            "coordinator_thread_topic_grouping",
            &grouping.to_string(),
        )
        .unwrap();
        let queued = chore(&db, &p, "Queued follow-up");
        let (turns, _) = history_at(&db, "file", &p, "File it", 100);
        let thread = promote(&db, &p, "Follow-up", &[&turns[0]], &[&queued]);
        let answered = db
            .refresh_coordinator_thread_activity(&thread.id, None, true, 200)
            .unwrap();
        assert_eq!(answered.status, expected, "grouping {grouping}");
    }
}
