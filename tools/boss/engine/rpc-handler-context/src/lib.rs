//! Request and publication contracts for RPC owners independent of the app runtime.

use std::sync::Arc;

use async_trait::async_trait;
use boss_protocol::{FrontendEvent, FrontendEventEnvelope};
use boss_work_db::{WorkDb, WorkItem};

/// The connection owns delivery, backpressure and shutdown.
pub trait ResponseSink: Send + Sync {
    fn enqueue(&self, envelope: FrontendEventEnvelope);
    fn is_closed(&self) -> bool;
}

impl<S: ResponseSink + ?Sized> ResponseSink for Arc<S> {
    fn enqueue(&self, envelope: FrontendEventEnvelope) {
        (**self).enqueue(envelope);
    }

    fn is_closed(&self) -> bool {
        (**self).is_closed()
    }
}

/// Only request metadata and the owner's typed services cross this boundary.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct RequestContext<S: ?Sized> {
    pub services: Arc<S>,
    pub work_db: Arc<WorkDb>,
    pub sink: Arc<dyn ResponseSink>,
    pub session_id: String,
    pub request_id: String,
    pub peer_pid: Option<i32>,
}

/// A typed handler returns its payload; ordinary failures retain the WorkError wire shape.
pub type RpcResult<T> = anyhow::Result<T>;

/// Route a typed single-reply handler through the connection's existing response sink.
pub async fn respond<S: ?Sized, R, F, Fut>(ctx: RequestContext<S>, request: R, handler: F)
where
    R: boss_protocol::rpc::RpcRequest,
    F: FnOnce(RequestContext<S>, R) -> Fut,
    Fut: std::future::Future<Output = RpcResult<R::Reply>>,
{
    let sink = ctx.sink.clone();
    let request_id = ctx.request_id.clone();
    match handler(ctx, request).await {
        Ok(reply) => send_response(&sink, &request_id, reply.into()),
        Err(error) => send_work_error(&sink, &request_id, error),
    }
}

#[async_trait]
pub trait WorkItemResolver: Send + Sync {
    async fn resolve_work_item_id(&self, id: &str) -> anyhow::Result<String>;
    async fn resolve_work_item_id_including_deleted(&self, id: &str) -> anyhow::Result<String>;
}

/// Called after a successful database mutation; the returned revision belongs
/// on that mutation's response, after all existing publication work completes.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct WorkInvalidation {
    pub session_id: String,
    pub request_id: String,
    pub topics: Vec<String>,
    pub reason: String,
    pub product_id: Option<String>,
    pub item_ids: Vec<String>,
}

#[async_trait]
pub trait WorkPublisher: Send + Sync {
    fn current_work_revision(&self) -> u64;
    async fn publish_work_invalidation(&self, invalidation: WorkInvalidation) -> u64;
    fn resolve_status_actor(&self, peer_pid: Option<i32>) -> &'static str;
    async fn resolve_write_basis(
        self: Arc<Self>,
        peer_pid: Option<i32>,
        session_id: &str,
        request_id: &str,
        source: &str,
    ) -> String;
    async fn observe_rpc(&self, _peer_pid: Option<i32>, _item: &WorkItem, _operation: &str, _started: bool) {}
}

pub fn send_response(sink: &(impl ResponseSink + ?Sized), request_id: &str, payload: FrontendEvent) {
    sink.enqueue(FrontendEventEnvelope::response(request_id.to_owned(), payload));
}

pub fn send_response_with_revision(
    sink: &(impl ResponseSink + ?Sized),
    request_id: &str,
    revision: u64,
    payload: FrontendEvent,
) {
    sink.enqueue(FrontendEventEnvelope::response_with_revision(
        request_id.to_owned(),
        revision,
        payload,
    ));
}

pub fn send_work_error(sink: &(impl ResponseSink + ?Sized), request_id: &str, error: impl std::fmt::Display) {
    send_response(
        sink,
        request_id,
        FrontendEvent::WorkError {
            message: error.to_string(),
        },
    );
}

pub fn send_push(sink: &(impl ResponseSink + ?Sized), payload: FrontendEvent) {
    sink.enqueue(FrontendEventEnvelope::push(payload));
}

#[cfg(feature = "test-support")]
pub mod test_support;

pub fn work_item_id(item: &WorkItem) -> String {
    match item {
        WorkItem::Product(product) => product.id.clone(),
        WorkItem::Project(project) => project.id.clone(),
        WorkItem::Task(task) | WorkItem::Chore(task) => task.id.clone(),
    }
}
