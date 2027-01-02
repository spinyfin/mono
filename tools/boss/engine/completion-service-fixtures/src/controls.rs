//! Test-only extensions on the production completion objects.
use boss_engine_completion::review_guide_capture::{PacketCollectFn, SourcePacketCollector};
use boss_engine_completion::{CompletionCollaborators, ReviewGuideWaitObservation, WorkerCompletionHandler};
use boss_execution_contracts::ExecutionPublisher;
use boss_pr_review_sources::SourcePacket;
use std::sync::Arc;
use std::time::Instant;

pub trait CompletionFixtureExt: Sized {
    fn with_collaborators(self, collaborators: CompletionCollaborators) -> Self;
    fn with_publisher(self, publisher: Arc<dyn ExecutionPublisher>) -> Self;
    fn set_review_guide_wait_clock(&self, now: Arc<dyn Fn() -> Instant + Send + Sync>);
    fn enable_review_guide_wait_observations(&self);
    fn review_guide_wait_observations(&self) -> Vec<ReviewGuideWaitObservation>;
}
impl CompletionFixtureExt for WorkerCompletionHandler {
    fn with_collaborators(self, collaborators: CompletionCollaborators) -> Self {
        self.__fixture_with_collaborators(collaborators)
    }
    fn with_publisher(self, publisher: Arc<dyn ExecutionPublisher>) -> Self {
        self.__fixture_with_publisher(publisher)
    }
    fn set_review_guide_wait_clock(&self, now: Arc<dyn Fn() -> Instant + Send + Sync>) {
        self.__fixture_set_review_guide_wait_clock(now);
    }
    fn enable_review_guide_wait_observations(&self) {
        self.__fixture_enable_review_guide_wait_observations();
    }
    fn review_guide_wait_observations(&self) -> Vec<ReviewGuideWaitObservation> {
        self.__fixture_review_guide_wait_observations()
    }
}

pub trait SourcePacketCollectorFixtureExt {
    fn fixture(collect: PacketCollectFn, packet: SourcePacket) -> Self;
}
impl SourcePacketCollectorFixtureExt for SourcePacketCollector {
    fn fixture(collect: PacketCollectFn, packet: SourcePacket) -> Self {
        Self::__fixture_fixture(collect, packet)
    }
}
