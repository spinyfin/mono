//! Which threads leave the list, and what brings them back.
use super::*;

/// A follow-up conversation whose only turn is at `START`.
fn follow_up() -> Chat {
    let mut chat = Chat::new();
    chat.open("thr_talk", Trigger::Followup, START);
    chat
}

/// A research thread whose agent reported one minute after `START`.
fn research() -> Chat {
    let mut chat = Chat::new();
    chat.open("thr_research", Trigger::Subagent, START);
    chat.launch_agent("thr_research", START);
    chat.report_agent("thr_research", START + MINUTE);
    assert_eq!(chat.status("thr_research"), Status::Reported);
    chat
}

#[test]
fn a_follow_up_clears_after_two_unrelated_owner_messages() {
    let mut chat = follow_up();
    chat.elsewhere(START + MINUTE);
    assert!(chat.sweep(START + 2 * MINUTE).is_empty());
    assert_eq!(chat.status("thr_talk"), Status::Active);

    chat.elsewhere(START + 3 * MINUTE);
    let finished = chat.sweep(START + 4 * MINUTE);

    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, Status::Resolved);
    assert_eq!(finished[0].close_reason.as_deref(), Some("question_answered"));
    assert!(chat.listed(false).is_empty());
    assert_eq!(chat.listed(true), ["thr_talk"]);
    assert_eq!(chat.history_len("thr_talk"), 1);
}

#[test]
fn a_follow_up_clears_after_two_quiet_hours() {
    let chat = follow_up();
    assert!(chat.sweep(START + 2 * HOUR - 1).is_empty());
    assert_eq!(chat.sweep(START + 2 * HOUR).len(), 1);
    assert_eq!(chat.status("thr_talk"), Status::Resolved);
}

#[test]
fn reading_a_thread_restarts_its_quiet_period() {
    let mut chat = follow_up();
    chat.elsewhere(START + MINUTE);
    chat.view("thr_talk", START + HOUR);
    chat.elsewhere(START + HOUR + MINUTE);

    assert!(chat.sweep(START + 3 * HOUR - 1).is_empty());
    assert_eq!(chat.sweep(START + 3 * HOUR).len(), 1);
}

#[test]
fn a_research_result_waits_to_be_read() {
    let mut chat = research();
    chat.elsewhere(START + 2 * MINUTE);
    chat.elsewhere(START + 3 * MINUTE);

    assert!(chat.sweep(START + 3 * HOUR).is_empty());
    assert_eq!(chat.status("thr_research"), Status::Reported);
}

#[test]
fn a_read_research_result_clears_after_one_unrelated_message() {
    let mut chat = research();
    chat.view("thr_research", START + 2 * MINUTE);
    assert!(chat.sweep(START + 3 * MINUTE).is_empty());

    chat.elsewhere(START + 4 * MINUTE);

    assert_eq!(chat.sweep(START + 5 * MINUTE).len(), 1);
    assert_eq!(chat.status("thr_research"), Status::Resolved);
}

#[test]
fn a_read_research_result_clears_after_fifteen_minutes() {
    let chat = research();
    let read = START + 2 * MINUTE;
    chat.view("thr_research", read);

    assert!(chat.sweep(read + 15 * MINUTE - 1).is_empty());
    assert_eq!(chat.sweep(read + 15 * MINUTE).len(), 1);
}

#[test]
fn replying_to_a_research_result_makes_it_a_follow_up() {
    let mut chat = research();
    chat.view("thr_research", START + 2 * MINUTE);
    chat.write_about("thr_research", START + 3 * MINUTE);
    chat.elsewhere(START + 4 * MINUTE);

    assert!(chat.sweep(START + 30 * MINUTE).is_empty());

    chat.elsewhere(START + 31 * MINUTE);
    assert_eq!(chat.sweep(START + 32 * MINUTE).len(), 1);
}

#[test]
fn a_running_agent_holds_its_thread() {
    let mut chat = Chat::new();
    chat.open("thr_research", Trigger::Subagent, START);
    chat.launch_agent("thr_research", START);
    chat.elsewhere(START + MINUTE);
    chat.elsewhere(START + 2 * MINUTE);

    assert!(chat.sweep(START + INACTIVITY + DAY).is_empty());
    assert_eq!(chat.status("thr_research"), Status::Active);
}

#[test]
fn an_inactive_thread_expires_and_item_progress_is_not_activity() {
    let mut chat = research();
    let turn = chat.say("Also about the cache", START + 2 * MINUTE);
    chat.join("thr_research", Trigger::Subagent, &turn, START + 2 * MINUTE);
    let task = chat.file(&turn, START + 3 * MINUTE);
    // Reopened to discuss it, then left alone; the item keeps moving.
    chat.db
        .set_coordinator_thread_closed("thr_research", false, START + 4 * MINUTE)
        .unwrap();
    chat.move_item(&task, "active");

    let config = PassConfig::new(true, true, 1, 0);
    let finished = run_pass(&chat.db, START + 4 * MINUTE + HOUR, config).unwrap().finished;

    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, Status::Expired);
    assert_eq!(finished[0].close_reason.as_deref(), Some("inactivity_expired"));
}

#[test]
fn an_unread_research_result_expires() {
    let chat = research();
    assert!(chat.sweep(START + MINUTE + INACTIVITY - 1).is_empty());

    assert_eq!(chat.sweep(START + MINUTE + INACTIVITY)[0].status, Status::Expired);
    assert_eq!(chat.listed(true), ["thr_research"]);
}

#[test]
fn a_hand_made_thread_stays_until_closed() {
    let mut chat = Chat::new();
    chat.db
        .save_coordinator_thread(&chat.seed("thr_mine", Trigger::Manual, START))
        .unwrap();
    chat.elsewhere(START + MINUTE);
    chat.elsewhere(START + 2 * MINUTE);

    assert!(chat.sweep(START + INACTIVITY + DAY).is_empty());
    assert_eq!(chat.status("thr_mine"), Status::Active);
}

#[test]
fn a_resolved_thread_returns_when_the_owner_writes_about_it() {
    let mut chat = follow_up();
    chat.sweep(START + 2 * HOUR);

    chat.write_about("thr_talk", START + 3 * HOUR);

    assert_eq!(chat.status("thr_talk"), Status::Active);
    assert_eq!(chat.listed(false), ["thr_talk"]);
    assert!(chat.sweep(START + 3 * HOUR + MINUTE).is_empty());
}

#[test]
fn a_resolved_thread_stays_gone_while_its_item_changes() {
    let mut chat = Chat::new();
    let turn = chat.open("thr_request", Trigger::Followup, START);
    let task = chat.file(&turn, START + MINUTE);
    assert_eq!(chat.status("thr_request"), Status::Resolved);

    for (minute, status) in [(2, "active"), (3, "in_review"), (4, "done")] {
        chat.move_item(&task, status);
        chat.db
            .refresh_coordinator_thread_activity("thr_request", None, false, START + minute * MINUTE)
            .unwrap();
        chat.db.settle_coordinator_threads(START + minute * MINUTE).unwrap();
        chat.sweep(START + minute * MINUTE);
        assert_eq!(chat.status("thr_request"), Status::Resolved, "{status}");
    }
}

#[test]
fn a_filed_thread_reopened_with_a_question_clears_as_a_follow_up() {
    let mut chat = Chat::new();
    let turn = chat.open("thr_request", Trigger::Followup, START);
    chat.file(&turn, START + MINUTE);

    chat.write_about("thr_request", START + HOUR);
    chat.db.settle_coordinator_threads(START + HOUR).unwrap();
    assert_eq!(chat.status("thr_request"), Status::Active);
    chat.elsewhere(START + HOUR + MINUTE);
    chat.elsewhere(START + HOUR + 2 * MINUTE);

    assert_eq!(chat.sweep(START + HOUR + 3 * MINUTE)[0].status, Status::Resolved);
}

#[test]
fn a_thread_closed_by_hand_returns_only_when_the_owner_asks() {
    let mut chat = follow_up();
    chat.db
        .set_coordinator_thread_closed("thr_talk", true, START + MINUTE)
        .unwrap();

    assert!(chat.sweep(START + INACTIVITY + DAY).is_empty());
    assert_eq!(chat.status("thr_talk"), Status::Closed);

    chat.write_about("thr_talk", START + INACTIVITY + 2 * DAY);
    assert_eq!(chat.status("thr_talk"), Status::Active);
}

#[test]
fn quiet_time_counts_from_a_manual_reopen() {
    let chat = follow_up();
    chat.db
        .set_coordinator_thread_closed("thr_talk", true, START + MINUTE)
        .unwrap();
    let reopened = START + INACTIVITY + DAY;
    chat.db
        .set_coordinator_thread_closed("thr_talk", false, reopened)
        .unwrap();

    assert!(chat.sweep(reopened + 2 * HOUR - 1).is_empty());
    assert_eq!(chat.sweep(reopened + 2 * HOUR)[0].status, Status::Resolved);
}

#[test]
fn the_kill_switches_leave_threads_alone() {
    let chat = follow_up();

    for config in [PassConfig::new(false, true, 72, 0), PassConfig::new(true, false, 72, 0)] {
        let pass = run_pass(&chat.db, START + INACTIVITY + DAY, config).unwrap();
        assert!(pass.finished.is_empty());
    }
    assert_eq!(chat.status("thr_talk"), Status::Active);
}

#[test]
fn an_unanswered_question_holds_a_thread_until_answered_or_expired() {
    for research_result in [false, true] {
        let mut chat = if research_result { research() } else { follow_up() };
        let id = if research_result { "thr_research" } else { "thr_talk" };
        let turn = chat.say("Please explain the options", START + 2 * MINUTE);
        chat.join(id, Trigger::Followup, &turn, START + 2 * MINUTE);
        chat.db.record_coordinator_turn_exchange(&turn, true, true).unwrap();
        chat.view(id, START + 3 * MINUTE);
        chat.elsewhere(START + 4 * MINUTE);
        chat.elsewhere(START + 5 * MINUTE);
        assert!(chat.sweep(START + 6 * MINUTE).is_empty());
        assert!(chat.sweep(START + 3 * HOUR).is_empty());
        assert_eq!(chat.sweep(START + 2 * MINUTE + INACTIVITY)[0].status, Status::Expired);
    }

    let mut chat = follow_up();
    chat.db
        .record_coordinator_turn_exchange("session:turn-1", true, true)
        .unwrap();
    assert!(chat.sweep(START + 3 * HOUR).is_empty());
    chat.write_about("thr_talk", START + 4 * HOUR);
    assert_eq!(chat.sweep(START + 6 * HOUR)[0].status, Status::Resolved);
}

#[test]
fn image_only_owner_turns_count_when_finished_without_per_request_exchanges() {
    let chat = follow_up();
    chat.persist_with_boundary("session:image-1", "", START + MINUTE, &["aaaa.png"], true);
    assert!(chat.sweep(START + 2 * MINUTE).is_empty());
    // An unfinished latest turn must not count yet.
    chat.persist("session:image-2", "", START + 3 * MINUTE, &["bbbb.png"]);
    assert!(chat.sweep(START + 4 * MINUTE).is_empty());
    chat.persist_with_boundary("session:image-2", "", START + 3 * MINUTE, &["bbbb.png"], true);
    assert_eq!(chat.sweep(START + 5 * MINUTE)[0].status, Status::Resolved);
}

#[test]
fn with_per_request_off_open_work_keeps_its_thread_until_finished() {
    let mut chat = Chat::new();
    chat.db.set_metadata("coordinator_thread_per_request", "false").unwrap();
    let task = chat
        .db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&chat.product.id)
                .name("Retry uploads")
                .autostart(false)
                .build(),
        )
        .unwrap();
    chat.open("thr_work", Trigger::Followup, START);
    chat.db
        .tag_coordinator_thread_cli(
            None,
            "thr_work",
            Some(&boss_protocol::CoordinatorThreadLink {
                target_kind: boss_protocol::CoordinatorThreadLinkKind::WorkItem,
                target_id: task.id.clone(),
                product_id: Some(chat.product.id.clone()),
            }),
            None,
            "manual",
            START + MINUTE,
        )
        .unwrap();
    chat.move_item(&task, "active");
    chat.elsewhere(START + 2 * MINUTE);
    chat.elsewhere(START + 3 * MINUTE);

    assert!(chat.sweep(START + 4 * MINUTE).is_empty());
    assert!(chat.sweep(START + INACTIVITY + DAY).is_empty());
    assert_eq!(chat.status("thr_work"), Status::Active);

    chat.move_item(&task, "done");
    let finished = chat.sweep(START + 5 * MINUTE);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, Status::Resolved);
}
