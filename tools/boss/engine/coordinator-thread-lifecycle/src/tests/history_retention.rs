//! A non-zero retention period deletes old turns for good.
use super::*;

const BOTH_IMAGES: &[&str] = &["aaaa.png", "bbbb.png"];
const SHARED_IMAGE: &[&str] = &["bbbb.png"];

/// A thread with one turn at `START` and one ten days later.
fn two_turns() -> Chat {
    let mut chat = Chat::new();
    chat.open("thr_talk", Trigger::Followup, START);
    chat.persist("session:turn-1", "About thr_talk", START, BOTH_IMAGES);
    chat.write_about("thr_talk", START + 10 * DAY);
    chat.persist("session:turn-2", "More about thr_talk", START + 10 * DAY, SHARED_IMAGE);
    chat
}

fn purge(chat: &Chat, now: i64, days: i64) -> CoordinatorHistoryPurge {
    run_pass(&chat.db, now, PassConfig::new(true, true, 72, days))
        .unwrap()
        .purged
}

#[test]
fn history_is_kept_forever_by_default() {
    let chat = two_turns();

    assert_eq!(purge(&chat, START + 4_000 * DAY, 0), CoordinatorHistoryPurge::default());
    assert_eq!(chat.history_len("thr_talk"), 2);
}

#[test]
fn old_turns_and_their_unshared_images_are_deleted() {
    let chat = two_turns();

    let purged = purge(&chat, START + 10 * DAY + HOUR, 7);

    assert_eq!(purged.turns, 1);
    assert_eq!(purged.orphaned_media, ["aaaa.png"]);
    assert_eq!(chat.history_len("thr_talk"), 1);
    assert_eq!(chat.listed(true), ["thr_talk"]);
}

#[test]
fn a_replayed_transcript_does_not_restore_a_deleted_turn() {
    let chat = two_turns();
    purge(&chat, START + 10 * DAY + HOUR, 7);

    chat.persist("session:turn-1", "About thr_talk", START, BOTH_IMAGES);

    assert!(!chat.db.coordinator_history_turn_exists("session:turn-1").unwrap());
}

#[test]
fn retention_runs_with_threads_off_but_not_with_the_sweep_off() {
    let chat = two_turns();
    let now = START + 10 * DAY + HOUR;

    let off = run_pass(&chat.db, now, PassConfig::new(false, true, 72, 7)).unwrap();
    assert_eq!(off.purged.turns, 0);
    let threads_off = run_pass(&chat.db, now, PassConfig::new(true, false, 72, 7)).unwrap();
    assert_eq!(threads_off.purged.turns, 1);
}

#[test]
fn orphaned_images_are_removed_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("aaaa.png");
    std::fs::write(&image, b"png").unwrap();

    remove_media(dir.path(), &["aaaa.png".into(), "gone.png".into()]);

    assert!(!image.exists());
}

#[test]
fn a_filename_mentioned_in_text_is_not_a_shared_image_reference() {
    let chat = two_turns();
    chat.persist(
        "session:turn-2",
        "We discussed aaaa.png",
        START + 10 * DAY,
        SHARED_IMAGE,
    );

    let purged = purge(&chat, START + 10 * DAY + HOUR, 7);

    assert_eq!(purged.orphaned_media, ["aaaa.png"]);
}
