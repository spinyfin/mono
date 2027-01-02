//! Tells subscribed frontends that stored token usage changed, so the Token
//! Usage window re-reads it then and not on a timer.

use super::*;
use boss_engine_callback_loops as callbacks;
use boss_protocol::TOPIC_TOKEN_USAGE;

/// How often the change counter is read. Reading it costs one atomic load.
const POLL: Duration = Duration::from_secs(5);

/// What the last look at the change counter found.
#[derive(Default)]
pub(super) struct SeenUsage {
    generation: u64,
    paging_enabled: bool,
}

impl ServerState {
    pub(super) fn spawn_token_usage_push(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let weak_state = Arc::downgrade(self);
        callbacks::spawn_custom(
            callbacks::Supervised("engine_token_usage_push"),
            callbacks::RegistrationSpec::new(
                "engine_token_usage_push",
                callbacks::CallbackKind::Sweep,
                callbacks::Schedule::fixed(POLL),
            ),
            Arc::new(tokio::sync::Mutex::new(SeenUsage::default())),
            move |pass_state: Arc<tokio::sync::Mutex<SeenUsage>>| {
                let weak_state = weak_state.clone();
                async move {
                    let Some(state) = weak_state.upgrade() else {
                        return false;
                    };
                    let mut pass_state = pass_state.lock().await;
                    state.publish_token_usage_change(&mut *pass_state).await;
                    true
                }
            },
            move |callback| async move {
                let pass_state = Arc::new(tokio::sync::Mutex::new(SeenUsage::default()));
                let mut interval = tokio::time::interval(POLL);

                loop {
                    interval.tick().await;
                    if !callback.invoke(pass_state.clone()).await {
                        return;
                    }
                }
            },
        )
    }

    pub(super) async fn publish_token_usage_change(&self, seen: &mut SeenUsage) {
        self.usage_page_cache.evict_idle(std::time::Instant::now());
        let generation = self.work_db.usage_generation();
        let paging_enabled = self
            .feature_flags
            .is_enabled(boss_feature_flags::TOKEN_USAGE_PAGING_FLAG);
        // Turning paging off pushes once: a window holding a paged report only
        // reads again when told to, and that read returns it to its own timer.
        let turned_off = seen.paging_enabled && !paging_enabled;
        let changed = paging_enabled && generation != seen.generation;
        *seen = SeenUsage {
            generation,
            paging_enabled,
        };
        if !(turned_off || changed) {
            return;
        }
        let envelope = FrontendEventEnvelope::push(FrontendEvent::TopicEvent {
            topic: TOPIC_TOKEN_USAGE.to_owned(),
            revision: generation,
            origin_session_id: String::new(),
            origin_request_id: None,
            event: TopicEventPayload::WorkInvalidated {
                reason: "token_usage".to_owned(),
                product_id: None,
                item_ids: Vec::new(),
                class: InvalidationClass::Structural,
            },
        });
        self.topic_broker.publish(TOPIC_TOKEN_USAGE, envelope).await;
    }
}
