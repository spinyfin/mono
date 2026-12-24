//! Trigger-3 lifecycle: open work holds the thread; finished work reports,
//! then resolves once viewed; unlinked/dormant efforts use their own window.
use super::*;
use boss_protocol::CreateProjectInput;
use boss_work_db::WorkDbTestCreators;

fn project(chat: &Chat, name: &str) -> boss_protocol::Project {
    chat.db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&chat.product.id)
                .name(name)
                .autostart(false)
                .build(),
        )
        .unwrap()
}

fn finish_project(chat: &Chat, project: &boss_protocol::Project) {
    for task in chat
        .db
        .list_tasks(&chat.product.id, Some(&project.id), None, true)
        .unwrap()
    {
        chat.move_item(&task, "done");
    }
    chat.db
        .update_work_item(&project.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
}

fn ongoing(chat: &mut Chat, id: &str, at: i64) -> String {
    let turn = chat.say("Working the effort", at);
    chat.join(id, Trigger::OngoingEffort, &turn, at);
    turn
}

#[test]
fn an_open_project_or_child_holds_an_ongoing_effort_active() {
    let mut chat = Chat::new();
    let project = project(&chat, "Cache");
    let mut thread = chat.seed("thr_effort", Trigger::OngoingEffort, START);
    thread.primary_project_id = Some(project.id.clone());
    chat.db.save_coordinator_thread(&thread).unwrap();
    ongoing(&mut chat, "thr_effort", START);

    assert!(chat.sweep(START + 100 * DAY).is_empty());
    assert_eq!(chat.status("thr_effort"), Status::Active);

    chat.db
        .update_work_item(&project.id, WorkItemPatch::builder().status("done").build())
        .unwrap();
    // The automatic design child is still open.
    assert!(chat.sweep(START + 100 * DAY + HOUR).is_empty());
    assert_eq!(chat.status("thr_effort"), Status::Active);
}

#[test]
fn a_finished_effort_reports_then_resolves_after_it_is_viewed() {
    let mut chat = Chat::new();
    let project = project(&chat, "Cache");
    let mut thread = chat.seed("thr_effort", Trigger::OngoingEffort, START);
    thread.primary_project_id = Some(project.id.clone());
    chat.db.save_coordinator_thread(&thread).unwrap();
    ongoing(&mut chat, "thr_effort", START);
    finish_project(&chat, &project);

    let reported_at = START + 200 * DAY;
    let finished = chat.sweep(reported_at);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, Status::Reported);

    chat.view("thr_effort", reported_at + MINUTE);
    let finished = chat.sweep(reported_at + 2 * MINUTE);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, Status::Resolved);
    assert!(chat.listed(false).is_empty());
}

#[test]
fn an_unlinked_ongoing_effort_uses_the_ongoing_inactivity_window() {
    let mut chat = Chat::new();
    ongoing(&mut chat, "thr_topic", START);

    assert!(chat.sweep(START + 13 * DAY).is_empty());
    let finished = chat.sweep(START + 14 * DAY);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].status, Status::Expired);
    assert_eq!(finished[0].close_reason.as_deref(), Some("inactivity_expired"));
}

#[test]
fn a_dormant_finished_effort_waits_to_be_viewed() {
    let mut chat = Chat::new();
    let project = project(&chat, "Cache");
    let mut thread = chat.seed("thr_effort", Trigger::OngoingEffort, START);
    thread.primary_project_id = Some(project.id.clone());
    chat.db.save_coordinator_thread(&thread).unwrap();
    ongoing(&mut chat, "thr_effort", START);
    finish_project(&chat, &project);

    let reported_at = START + DAY;
    assert_eq!(chat.sweep(reported_at)[0].status, Status::Reported);
    assert!(chat.sweep(reported_at + 14 * DAY).is_empty());
    assert_eq!(chat.status("thr_effort"), Status::Reported);

    chat.view("thr_effort", reported_at + 15 * DAY);
    assert_eq!(chat.sweep(reported_at + 15 * DAY + MINUTE)[0].status, Status::Resolved);
}

#[test]
fn an_open_chore_keeps_a_cross_project_effort_active() {
    let mut chat = Chat::new();
    let project = project(&chat, "Cache");
    finish_project(&chat, &project);
    let chore = chat
        .db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(&chat.product.id)
                .name("Investigate cache")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let mut thread = chat.seed("thr_effort", Trigger::OngoingEffort, START);
    thread.primary_project_id = Some(project.id.clone());
    thread.links = vec![
        boss_protocol::CoordinatorThreadLink {
            target_kind: boss_protocol::CoordinatorThreadLinkKind::Project,
            target_id: project.id.clone(),
            product_id: None,
        },
        boss_protocol::CoordinatorThreadLink {
            target_kind: boss_protocol::CoordinatorThreadLinkKind::WorkItem,
            target_id: chore.id.clone(),
            product_id: None,
        },
    ];
    chat.db.save_coordinator_thread(&thread).unwrap();
    ongoing(&mut chat, "thr_effort", START);

    assert!(chat.sweep(START + 100 * DAY).is_empty());
    assert_eq!(chat.status("thr_effort"), Status::Active);

    chat.move_item(&chore, "done");
    assert_eq!(chat.sweep(START + 100 * DAY + HOUR)[0].status, Status::Reported);
}

#[test]
fn ongoing_nondefault_inactivity_and_kill_switch_are_honored() {
    let mut chat = Chat::new();
    ongoing(&mut chat, "topic", START);
    let config = PassConfig::new(true, true, 72, 0).with_ongoing_effort_inactivity_days(3);
    assert!(run_pass(&chat.db, START + 2 * DAY, config).unwrap().finished.is_empty());
    assert!(
        run_pass(&chat.db, START + 4 * DAY, config.with_ongoing_efforts_enabled(false))
            .unwrap()
            .finished
            .is_empty()
    );
    assert_eq!(chat.status("topic"), Status::Active);
    let finished = run_pass(&chat.db, START + 3 * DAY, config).unwrap().finished;
    assert_eq!(finished[0].status, Status::Expired);
}
