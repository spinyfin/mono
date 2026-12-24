//! Retention filters a replay before the live archiver copies prompt media.
use super::*;
use crate::app::coordinator_history::{coordinator_chat_media_root, live_history_archiver};
use boss_engine_coordinator_chat::GenerationStore;
use boss_engine_runtime::coordinator_tmux::chat_backend::ChatLaunchContext;
use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageImage, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole, CoordinatorChatTurnBoundaryItem,
};
use std::fs;

fn image_turn(seq: u64, at: u64, path: &str) -> Vec<CoordinatorChatItem> {
    vec![
        CoordinatorChatItem {
            id: format!("prompt-{seq}"),
            seq,
            updated_seq: seq,
            ts_ms: at,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Operator)
                    .text("Please inspect this image")
                    .images(vec![
                        CoordinatorChatMessageImage::builder()
                            .path(path)
                            .mime_type("image/png")
                            .byte_len(3)
                            .build(),
                    ])
                    .build(),
            ),
        },
        CoordinatorChatItem {
            id: format!("end-{seq}"),
            seq: seq + 1,
            updated_seq: seq + 1,
            ts_ms: at,
            kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                agent_initiated: false,
                error: None,
                origin: None,
                stop_reason: Some("end_turn".into()),
                origin_detail: None,
            }),
        },
    ]
}

#[tokio::test]
async fn replay_drops_purged_turns_before_writing_media_but_keeps_cutoff_turns() {
    let (state, dir) = test_server_state();
    let root = dir.path().join("coordinator-chat");
    let generation = GenerationStore::new(&root).create().unwrap();
    fs::create_dir_all(generation.images_dir()).unwrap();
    fs::write(generation.images_dir().join("old.image"), b"old").unwrap();
    fs::write(generation.images_dir().join("kept.image"), b"new").unwrap();
    state.set_test_chat_launch_overrides(Some(
        ChatLaunchContext::builder()
            .generation_store_root_override(root)
            .build(),
    ));
    let old = image_turn(1, 1000, "images/old.image");
    let kept = image_turn(3, 2000, "images/kept.image");
    let (mut archive, worker) = live_history_archiver(&state, generation.id());
    for item in old.iter().chain(&kept) {
        archive.upsert_item(item.clone());
    }
    drop(archive);
    worker.await.unwrap();

    let media = coordinator_chat_media_root(&state).unwrap();
    assert_eq!(
        fs::read_dir(&media).unwrap().count(),
        2,
        "both source images were archived"
    );
    let purged = state.work_db.purge_coordinator_history(2000).unwrap();
    assert_eq!(purged.turns, 1);
    assert_eq!(purged.orphaned_media.len(), 1);
    let old_media = media.join(&purged.orphaned_media[0]);
    fs::remove_file(&old_media).unwrap();

    // A new archiver sees the entire surviving transcript, as after a restart.
    let (mut archive, worker) = live_history_archiver(&state, generation.id());
    for item in old.into_iter().chain(kept) {
        archive.upsert_item(item);
    }
    drop(archive);
    worker.await.unwrap();

    assert!(
        !old_media.exists(),
        "a purged turn must be filtered before media is copied"
    );
    assert_eq!(fs::read_dir(&media).unwrap().count(), 1);
    let page = state.work_db.fetch_coordinator_history_page(None, None, 50).unwrap();
    assert_eq!(page.items.len(), 2, "the turn exactly at the cutoff survives replay");
}
