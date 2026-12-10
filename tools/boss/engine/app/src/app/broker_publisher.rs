//! The production [`ExecutionPublisher`]: fans execution and board changes out
//! on the topic broker and exposes the engine's experiment eligibility.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use boss_execution_contracts::ExecutionPublisher;
use boss_protocol::{
    FrontendEvent, FrontendEventEnvelope, InvalidationClass, TopicEventPayload, execution_topic, work_product_topic,
};
use boss_work_db::WorkDb;

use super::{DecisionNotifications, TopicBroker};

#[derive(bon::Builder)]
#[builder(builder_type(vis = "pub(in crate::app)"), start_fn(vis = "pub(in crate::app)"))]
pub struct BrokerExecutionPublisher {
    work_db: Arc<WorkDb>,
    #[builder(default)]
    thread_state: std::sync::OnceLock<std::sync::Weak<super::ServerState>>,
    event_bus: Arc<boss_event_bus::EventBus>,
    topic_broker: Arc<TopicBroker>,
    work_revision: Arc<AtomicU64>,
    metrics: Arc<boss_metrics::Registry>,
    /// Late-bound kick function set after the coordinator is created.
    /// `None` until [`BrokerExecutionPublisher::set_kick`] is called;
    /// `kick_scheduler` is a no-op until the coordinator is wired up.
    #[builder(default)]
    kick: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// Late-bound re-push of the queued-card order after a board invalidation:
    /// the ready queue is reordered by the same writes that invalidate cards.
    #[builder(default)]
    queue_changed: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// Late-bound shared feature-flags store, set once it has been loaded.
    /// `None` until [`BrokerExecutionPublisher::set_feature_flags`] is called;
    /// `experiment_treated` reports control until then.
    #[builder(default)]
    feature_flags: std::sync::OnceLock<Arc<boss_feature_flags::FeatureFlagsStore>>,
}

impl BrokerExecutionPublisher {
    pub(super) fn set_thread_state(&self, state: std::sync::Weak<super::ServerState>) {
        let _ = self.thread_state.set(state);
    }

    pub(super) fn set_kick(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.kick.set(Arc::new(f));
    }

    pub fn set_feature_flags(&self, flags: Arc<boss_feature_flags::FeatureFlagsStore>) {
        let _ = self.feature_flags.set(flags);
    }

    pub(super) fn set_queue_changed(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.queue_changed.set(Arc::new(f));
    }

    async fn publish_classified_work_item_changed(
        &self,
        product_id: &str,
        work_item_id: &str,
        reason: &str,
        class: InvalidationClass,
    ) {
        self.topic_broker.refresh_decisions(&self.work_db, false).await;
        if let Some(state) = self.thread_state.get().and_then(std::sync::Weak::upgrade) {
            super::coordinator_thread_reconciliation::work_changed(&state, &[work_item_id.to_owned()]);
        }
        tracing::info!(
            source = "execution",
            reason,
            class = class.as_str(),
            product_id,
            item_count = 1,
            topic_count = 1,
            "work invalidation fanout"
        );
        boss_engine_runtime::board_invalidation_metrics::record_push(
            &self.metrics,
            boss_engine_runtime::board_invalidation_metrics::SOURCE_EXECUTION,
            class,
        );
        let revision = self.work_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let item_ids = vec![work_item_id.to_owned()];
        // A status change here can hold or release a dependent in another
        // product, whose board only listens to its own topic.
        let peers = match class {
            InvalidationClass::Structural => {
                super::handler_helpers::dependency_peer_products(&self.work_db, product_id, &item_ids)
            }
            InvalidationClass::Runtime => Vec::new(),
        };
        for product_id in std::iter::once(product_id.to_owned()).chain(peers) {
            let topic = work_product_topic(&product_id);
            let event = FrontendEvent::TopicEvent {
                topic: topic.clone(),
                revision,
                origin_session_id: String::new(),
                origin_request_id: None,
                event: TopicEventPayload::WorkInvalidated {
                    reason: reason.to_owned(),
                    product_id: Some(product_id),
                    item_ids: item_ids.clone(),
                    class,
                },
            };
            self.topic_broker
                .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
                .await;
        }
        if let Some(queue_changed) = self.queue_changed.get() {
            queue_changed();
        }
    }
}

#[async_trait]
impl ExecutionPublisher for BrokerExecutionPublisher {
    async fn request_pr_reconcile(&self, pr_url: &str) {
        self.event_bus.publish(boss_event_bus::Event::PrReconcileRequested {
            pr_url: pr_url.to_owned(),
        });
    }

    async fn publish(&self, execution_id: &str, work_item_id: &str, status: &str, reason: &str) {
        let revision = self.work_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let topic = execution_topic(execution_id);
        let event = FrontendEvent::TopicEvent {
            topic: topic.clone(),
            revision,
            origin_session_id: String::new(),
            origin_request_id: None,
            event: TopicEventPayload::ExecutionInvalidated {
                reason: reason.to_owned(),
                execution_id: execution_id.to_owned(),
                work_item_id: work_item_id.to_owned(),
                status: status.to_owned(),
            },
        };
        self.topic_broker
            .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
            .await;
    }

    async fn publish_work_item_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
        self.publish_classified_work_item_changed(product_id, work_item_id, reason, InvalidationClass::Structural)
            .await;
    }

    async fn publish_work_item_runtime_changed(&self, product_id: &str, work_item_id: &str, reason: &str) {
        self.publish_classified_work_item_changed(product_id, work_item_id, reason, InvalidationClass::Runtime)
            .await;
    }

    async fn publish_frontend_event_on_product(&self, product_id: &str, event: FrontendEvent) {
        let revision = self.work_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let topic = work_product_topic(product_id);
        self.topic_broker
            .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
            .await;
    }

    fn kick_scheduler(&self) {
        if let Some(f) = self.kick.get() {
            f();
        }
    }

    /// Reads the arm the PR family holds, so a decision made here agrees with what the family's
    /// launches record even after the split flag has moved.
    fn experiment_treated(&self, experiment_key: &str, family_root_id: &str) -> bool {
        self.feature_flags.get().is_some_and(|flags| {
            boss_engine_completion::family_experiment_arm(&self.work_db, flags, family_root_id, experiment_key)
                .is_some_and(boss_feature_flags::ExperimentArm::is_treated)
        })
    }

    fn feature_flag_enabled(&self, flag_name: &str) -> bool {
        self.feature_flags
            .get()
            .is_some_and(|flags| flags.is_enabled(flag_name))
    }
}
