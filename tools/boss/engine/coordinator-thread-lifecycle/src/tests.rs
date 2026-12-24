use boss_protocol::{
    CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageImage, CoordinatorChatMessageItem,
    CoordinatorChatMessageRole, CoordinatorChatTurnBoundaryItem, CoordinatorThreadCreationTrigger as Trigger,
    CoordinatorThreadStatus as Status, CreateChoreInput, CreateProductInput, Product, Task, WorkItemPatch,
};
use boss_work_db::{CoordinatorHistoryItemInput, CoordinatorHistorySessionInput, CoordinatorHistoryTurnInput};
use boss_work_db_fixtures::WorkDbFixtures;

use super::*;

mod history_retention;
mod ongoing_effort;
mod thread_rules;

/// An archived image reference, as the history archiver writes it.
fn image(name: &str) -> CoordinatorChatMessageImage {
    CoordinatorChatMessageImage::builder()
        .path(format!("coordinator-chat-media/{name}"))
        .mime_type("image/png")
        .byte_len(1)
        .build()
}

const MINUTE: i64 = MINUTE_MS;
const HOUR: i64 = HOUR_MS;
const DAY: i64 = DAY_MS;
/// The default inactivity period.
const INACTIVITY: i64 = 72 * HOUR;
/// When each replayed conversation starts.
const START: i64 = 400 * DAY;

/// A coordinator conversation on a clock the test controls.
struct Chat {
    _dir: tempfile::TempDir,
    db: WorkDb,
    product: Product,
    turns: usize,
}

impl Chat {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("state.db")).unwrap();
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Alpha")
                    .repo_remote_url("https://github.com/example/repository")
                    .build(),
            )
            .unwrap();
        Self {
            _dir: dir,
            db,
            product,
            turns: 0,
        }
    }

    /// Archive one finished owner turn at `at`. Returns its id.
    fn say(&mut self, owner: &str, at: i64) -> String {
        self.turns += 1;
        let turn = format!("session:turn-{}", self.turns);
        self.persist(&turn, owner, at, &[]);
        self.db.record_coordinator_turn_exchange(&turn, true, false).unwrap();
        turn
    }

    fn persist(&self, turn: &str, owner: &str, at: i64, images: &[&str]) {
        self.persist_with_boundary(turn, owner, at, images, false);
    }

    fn persist_with_boundary(&self, turn: &str, owner: &str, at: i64, images: &[&str], boundary: bool) {
        let message = CoordinatorChatMessageItem::builder()
            .role(CoordinatorChatMessageRole::Operator)
            .text(owner)
            .images(images.iter().map(|name| image(name)).collect())
            .build();
        let archived = CoordinatorChatItem {
            id: format!("{turn}:prompt"),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1,
            kind: CoordinatorChatItemKind::Message(message),
        };
        let item = CoordinatorHistoryItemInput::builder()
            .item_uid(format!("{turn}:prompt"))
            .item_id(format!("{turn}:prompt"))
            .item_seq(1)
            .created_at_ms(at)
            .item_kind("message")
            .item_json(serde_json::to_string(&archived).unwrap())
            .searchable_text(owner)
            .build();
        let mut items = vec![item];
        if boundary {
            let end = CoordinatorChatItem {
                id: format!("{turn}:end"),
                seq: 2,
                updated_seq: 2,
                ts_ms: at as u64,
                kind: CoordinatorChatItemKind::TurnBoundary(CoordinatorChatTurnBoundaryItem {
                    agent_initiated: false,
                    error: None,
                    origin: None,
                    stop_reason: Some("end_turn".into()),
                    origin_detail: None,
                }),
            };
            items.push(
                CoordinatorHistoryItemInput::builder()
                    .item_uid(&end.id)
                    .item_id(&end.id)
                    .item_seq(2)
                    .created_at_ms(at)
                    .item_kind("turn_boundary")
                    .item_json(serde_json::to_string(&end).unwrap())
                    .build(),
            );
        }
        let input = CoordinatorHistoryTurnInput::builder()
            .turn_uid(turn)
            .turn_seq(self.turns as i64)
            .primary_product_id(&self.product.id)
            .product_source("selected_product")
            .product_ids(vec![self.product.id.clone()])
            .owner_excerpt(owner)
            .started_at_ms(at)
            .ended_at_ms(at)
            .items(items)
            .build();
        let session = CoordinatorHistorySessionInput::builder()
            .session_id("session")
            .driver("claude")
            .source_key("session")
            .source_kind("live")
            .started_at_ms(1)
            .build();
        self.db.persist_coordinator_history_session(&session, &[input]).unwrap();
    }

    fn seed(&self, id: &str, trigger: Trigger, at: i64) -> CoordinatorThreadSummary {
        CoordinatorThreadSummary::builder()
            .id(id)
            .primary_product_id(&self.product.id)
            .title(id)
            .creation_trigger(trigger)
            .created_at(at)
            .updated_at(at)
            .last_activity_at(at)
            .build()
    }

    /// Open a thread holding a new owner turn at `at`.
    fn open(&mut self, id: &str, trigger: Trigger, at: i64) -> String {
        let turn = self.say(&format!("About {id}"), at);
        self.join(id, trigger, &turn, at);
        self.db.track_coordinator_threads(&[id.to_owned()]).unwrap();
        turn
    }

    /// Put `turn` in the thread, as reconciliation does for a turn about it.
    fn join(&self, id: &str, trigger: Trigger, turn: &str, at: i64) {
        self.db
            .reconcile_coordinator_thread(
                &self.seed(id, trigger, at),
                &[turn.to_owned()],
                "utility_followup",
                true,
            )
            .unwrap();
    }

    /// The owner writes about the thread at `at`.
    fn write_about(&mut self, id: &str, at: i64) {
        let turn = self.say(&format!("More about {id}"), at);
        self.join(id, Trigger::Followup, &turn, at);
    }

    fn elsewhere(&mut self, at: i64) {
        self.say("Something unrelated", at);
    }

    fn view(&self, id: &str, at: i64) {
        self.db.mark_coordinator_threads_seen(Some(id), None, at).unwrap();
    }

    fn launch_agent(&self, id: &str, at: i64) {
        self.db
            .record_coordinator_thread_agent_launch(&[id.to_owned()], at)
            .unwrap();
        self.db
            .refresh_coordinator_thread_activity(id, Some("Investigating"), false, at)
            .unwrap();
    }

    fn report_agent(&self, id: &str, at: i64) {
        self.db
            .refresh_coordinator_thread_activity(id, Some("The cache is cold"), true, at)
            .unwrap();
    }

    /// File a work item from the thread in `turn`, and settle as the engine does.
    fn file(&self, turn: &str, at: i64) -> Task {
        let task = self
            .db
            .fixture_chore(
                CreateChoreInput::builder()
                    .product_id(&self.product.id)
                    .name("Retry uploads")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        self.db
            .record_coordinator_latent_work(turn, std::slice::from_ref(&task.id))
            .unwrap();
        self.db.settle_coordinator_threads(at).unwrap();
        task
    }

    fn move_item(&self, task: &Task, status: &str) {
        self.db
            .update_work_item(&task.id, WorkItemPatch::builder().status(status).build())
            .unwrap();
    }

    fn sweep(&self, now: i64) -> Vec<CoordinatorThreadSummary> {
        let config = PassConfig::new(true, true, 72, 0);
        run_pass(&self.db, now, config).unwrap().finished
    }

    fn status(&self, id: &str) -> Status {
        self.db.get_coordinator_thread(id).unwrap().unwrap().status
    }

    fn history_len(&self, id: &str) -> usize {
        self.db
            .fetch_coordinator_thread_history_page(None, None, Some(id), 50)
            .unwrap()
            .items
            .len()
    }

    fn listed(&self, include_closed: bool) -> Vec<String> {
        self.db
            .list_coordinator_threads(Some(&self.product.id), include_closed, None, 50)
            .unwrap()
            .into_iter()
            .map(|thread| thread.id)
            .collect()
    }
}
