//! Coordinator chat RPCs over a process-local [`CoordinatorRuntime`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use boss_engine_coordinator_chat::{
    ChatPush, ChatService, ConnectionStatus, ImageSource, PromptImageRef, is_safe_image_id,
    uploaded_image_belongs_to_device,
};
use boss_engine_coordinator_instances::{CoordinatorInstanceId, DEVICE_INSTANCE_PREFIX};
use boss_protocol::{
    CoordinatorChatConnectionState, CoordinatorChatHistoryPage, CoordinatorChatTopicUpdate, CoordinatorChatView,
};
use boss_protocol_client::v1::*;
use boss_work_db::{CoordinatorHistoryCursor, MAIN_COORDINATOR_INSTANCE_ID};
use futures::StreamExt;
use futures::stream::BoxStream;
use prost::Message;
use tokio::sync::{broadcast, mpsc, watch};
use tonic::{Request, Response, Status};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor, LocalPeerClass};
use crate::coordinator_mapping::{self as map, prompt_chat_image};
use crate::limits::ClientApiLimits;
use crate::method_policy::MethodPolicy;
use crate::stream_gate::{RemoteStreamGate, gated_replay};

/// Per-operation caller policies for `CoordinatorService`.
pub(crate) const POLICIES: &[MethodPolicy] = &[
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/ListInstances"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/EnsureInstance"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/WatchConversation"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/SendMessage"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/UploadChatImage"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/GetChatImage"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/AnswerPermission"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/CancelTurn"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/StopTurn"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/RecreateInstance"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/ListHistory"),
    MethodPolicy::operator_device_rpc("/boss.client.v1.CoordinatorService/SetConversationCleared"),
];

/// One live or listed coordinator instance, as the gRPC layer projects it.
#[derive(Debug, Clone)]
pub struct InstanceSnapshot {
    pub instance_id: String,
    pub generation_id: String,
    pub display_name: String,
    pub state: CoordinatorChatConnectionState,
}

/// Process-local coordinator registry and history, implemented by the engine app
/// (and by in-process test doubles). `client-grpc` does not depend on `engine/app`.
/// Errors are `Box<Status>` so helper/`async_trait` methods stay under clippy's
/// `result_large_err` limit; tonic handlers unbox at the wire boundary.
#[async_trait::async_trait]
pub trait CoordinatorRuntime: Send + Sync {
    async fn list_instances(&self) -> Result<Vec<InstanceSnapshot>, Box<Status>>;
    async fn ensure_instance(&self, instance_id: &str) -> Result<InstanceSnapshot, Box<Status>>;
    async fn live_or_ensure(&self, instance_id: &str) -> Result<ChatService, Box<Status>>;
    async fn live(&self, instance_id: &str) -> Result<Option<ChatService>, Box<Status>>;
    /// Read an image from a generation directory without starting a session.
    async fn read_generation_image(
        &self,
        instance_id: &str,
        generation_id: &str,
        image_id: &str,
    ) -> Result<(Vec<u8>, PromptImageRef), Box<Status>>;
    /// When false, remote `device:<id>` requests route to `main`.
    fn remote_instances_enabled(&self) -> bool {
        true
    }
    fn route_remote_instance(&self, requested: &str) -> String {
        requested.to_owned()
    }
    async fn recreate(&self, instance_id: &str, expected_generation_id: &str) -> Result<InstanceSnapshot, Box<Status>>;
    async fn stop_instance(&self, instance_id: &str) -> Result<(), Box<Status>>;
    async fn list_history(
        &self,
        instance_ids: Option<&[String]>,
        product_id: Option<&str>,
        page_size: u32,
        before: Option<&CoordinatorHistoryCursor>,
    ) -> Result<CoordinatorChatHistoryPage, Box<Status>>;
    /// What `instance_id`'s chat shows after "Clear chat".
    fn chat_view(&self, _instance_id: &str) -> CoordinatorChatView {
        CoordinatorChatView::default()
    }
    /// Clear (`cleared`) or restore `instance_id`'s chat.
    async fn set_chat_cleared(&self, _instance_id: &str, _cleared: bool) -> Result<CoordinatorChatView, Box<Status>> {
        Err(Status::unimplemented("clearing the chat is not supported").into())
    }
    /// Ticks whenever any conversation's [`Self::chat_view`] changes.
    fn chat_view_changes(&self) -> watch::Receiver<u64> {
        watch::channel(0).1
    }
}

#[derive(Clone)]
pub struct Coordinators {
    pub auth: ClientAuthInterceptor,
    pub runtime: Option<Arc<dyn CoordinatorRuntime>>,
    pub shutdown: tokio::sync::watch::Receiver<bool>,
}

const IMAGE_CHUNK: usize = 64 * 1024;

/// Activity text changes on every child tool event. Coalesce those roster
/// refreshes; count and status changes are still sent immediately.
const ROSTER_ACTIVITY_COALESCE: std::time::Duration = std::time::Duration::from_millis(500);

enum WatchEvent {
    Shutdown,
    Interrupt,
    Status(Result<(), watch::error::RecvError>),
    View,
    RosterActivity,
    Push(Result<Box<ChatPush>, broadcast::error::RecvError>),
}

/// Access gate, kill switches, frame budget, and shown conversation for one
/// `WatchConversation`. The idle poll loop and the attached stream share it, so
/// revocation and the client network switch apply to both.
#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
struct WatchContext {
    gate: RemoteStreamGate,
    flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    max_frame_bytes: Option<usize>,
    runtime: Arc<dyn CoordinatorRuntime>,
    instance_id: String,
    /// The view revision of what the client already holds.
    client_view_revision: u64,
}

impl Coordinators {
    fn runtime(&self) -> Result<&Arc<dyn CoordinatorRuntime>, Box<Status>> {
        self.runtime
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("coordinator runtime is not configured").into())
    }

    async fn live_for(&self, caller: &CallerIdentity, instance_id: &str) -> Result<ChatService, Box<Status>> {
        let instance_id = self.authorized_instance(caller, instance_id)?;
        self.runtime()?.live_or_ensure(&instance_id).await
    }

    async fn require_live(&self, caller: &CallerIdentity, instance_id: &str) -> Result<ChatService, Box<Status>> {
        let instance_id = self.authorized_instance(caller, instance_id)?;
        self.runtime()?
            .live(&instance_id)
            .await?
            .ok_or_else(|| Status::failed_precondition("the chat backend is not running").into())
    }

    fn authorized_instance(&self, caller: &CallerIdentity, requested: &str) -> Result<String, Box<Status>> {
        let instance_id = resolve_instance_id(caller, requested)?;
        if matches!(caller, CallerIdentity::RemotePairedDevice(_)) {
            Ok(self.runtime()?.route_remote_instance(&instance_id))
        } else {
            Ok(instance_id)
        }
    }

    fn caller_device_id(caller: &CallerIdentity) -> &str {
        match caller {
            CallerIdentity::RemotePairedDevice(device) => device.device_id.as_str(),
            _ => "",
        }
    }

    async fn conversation_stream_for(
        &self,
        service: ChatService,
        resume: Option<Cursor>,
        mut ctx: WatchContext,
    ) -> Result<BoxStream<'static, Result<ConversationFrame, Status>>, Box<Status>> {
        ctx.gate.check()?;
        // Count the watcher before catch-up starts so the idle reaper cannot
        // reap the generation while this stream is being established.
        let watcher = service.watch();
        let mut pushes = service.subscribe();
        let mut status = service.status();
        // Subscribe before reading, so no clear falls between the two.
        let mut views = ctx.runtime.chat_view_changes();
        let mut view = ctx.runtime.chat_view(&ctx.instance_id);
        let (catch_up, mut tracker, mut last_state) = catch_up_frames(&service, resume, &ctx, &view)
            .await
            .map_err(|error| *error)?;
        let mut shutdown = self.shutdown.clone();
        let mut dedupe = LiveDedupe::default();
        for frame in &catch_up {
            dedupe.observe_frame(frame);
        }
        let buffer_shutdown = shutdown.clone();
        let catch_up_stream = gated_replay(catch_up, ctx.gate.clone(), shutdown.clone());
        let flags = ctx.flags.clone();
        let live_stream = async_stream::try_stream! {
            let mut pending_roster_refresh = false;
            let mut roster_refresh_at = tokio::time::Instant::now();
            loop {
                if *shutdown.borrow() {
                    break;
                }
                if matches!(*status.borrow(), ConnectionStatus::Stopped { .. }) {
                    Err(Status::unavailable("the coordinator chat service is no longer running"))?;
                }
                ctx.gate.check().map_err(|error| *error)?;
                let roster_refresh = tokio::time::sleep_until(roster_refresh_at);
                tokio::pin!(roster_refresh);
                let event = tokio::select! {
                    biased;
                    _ = shutdown.changed() => WatchEvent::Shutdown,
                    result = status.changed() => WatchEvent::Status(result),
                    _ = ctx.gate.interrupted() => WatchEvent::Interrupt,
                    _ = &mut roster_refresh, if pending_roster_refresh => WatchEvent::RosterActivity,
                    Ok(()) = views.changed() => WatchEvent::View,
                    push = pushes.recv() => WatchEvent::Push(push.map(Box::new)),
                };
                match event {
                    WatchEvent::Shutdown => break,
                    WatchEvent::Interrupt => {}
                    WatchEvent::Status(Ok(())) => {}
                    WatchEvent::Status(Err(_)) => {
                        Err(Status::unavailable("the coordinator chat service terminated"))?;
                    }
                    WatchEvent::RosterActivity => {
                        pending_roster_refresh = false;
                        let mut state = map::conversation_state(&last_state);
                        tracker.stamp(&mut state, ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG));
                        state = stamp_view(state, &view);
                        yield frame(
                            service.generation_id(),
                            dedupe.last_seq,
                            conversation_frame::Body::State(state),
                        );
                    }
                    WatchEvent::Push(Ok(push)) => {
                        let same_epoch = push.generation == service.generation_id();
                        let roster_enabled = ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG);
                        let is_hidden = hidden(&push.update, &view);
                        let mut activity_refresh = false;
                        let agents_changed = if same_epoch {
                            match &push.update {
                                CoordinatorChatTopicUpdate::Item { item } => {
                                    let before_counts = tracker.counts();
                                    let before_signature = roster_enabled.then(|| tracker.roster_signature());
                                    let changed = tracker.observe_item(item);
                                    tracker.note_item_visibility(&item.id, !is_hidden);
                                    let counts_changed = tracker.counts() != before_counts;
                                    if roster_enabled {
                                        let status_changed = before_signature
                                            .is_some_and(|before| before != tracker.roster_signature());
                                        let urgent = counts_changed || status_changed;
                                        activity_refresh = changed && !urgent;
                                        urgent
                                    } else {
                                        counts_changed
                                    }
                                },
                                CoordinatorChatTopicUpdate::State { state } => {
                                    last_state = state.clone();
                                    false
                                }
                                _ => false,
                            }
                        } else {
                            false
                        };
                        let mut emitted_state = false;
                        if !is_hidden
                            && let Some(mut f) = live_frame(service.generation_id(), *push, &mut dedupe)
                        {
                            if let Some(conversation_frame::Body::State(state)) = &mut f.body {
                                tracker.stamp(state, ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG));
                                (state.cleared, state.view_revision) = (view.cleared(), view.revision);
                                emitted_state = true;
                            }
                            yield f;
                        }
                        if emitted_state || agents_changed {
                            pending_roster_refresh = false;
                        }
                        if agents_changed && !emitted_state {
                            let mut state = map::conversation_state(&last_state);
                            tracker.stamp(&mut state, ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG));
                            state = stamp_view(state, &view);
                            yield frame(
                                service.generation_id(),
                                dedupe.last_seq,
                                conversation_frame::Body::State(state),
                            );
                        } else if activity_refresh && !pending_roster_refresh {
                            pending_roster_refresh = true;
                            roster_refresh_at = tokio::time::Instant::now() + ROSTER_ACTIVITY_COALESCE;
                        }
                    }
                    resync @ (WatchEvent::View | WatchEvent::Push(Err(broadcast::error::RecvError::Lagged(_)))) => {
                        let next = ctx.runtime.chat_view(&ctx.instance_id);
                        // Ticks cover every conversation; only this one's matter.
                        if matches!(resync, WatchEvent::View) && next.revision == view.revision {
                            continue;
                        }
                        view = next;
                        let (frames, next_tracker, next_state) = catch_up_snapshot(&service, ResetReason::CursorExpired, ctx.max_frame_bytes, &view, ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG))
                            .await
                            .map_err(|error| *error)?;
                        tracker = next_tracker;
                        last_state = next_state;
                        pending_roster_refresh = false;
                        dedupe = LiveDedupe::default();
                        for frame in frames {
                            dedupe.observe_frame(&frame);
                            ctx.gate.check().map_err(|error| *error)?;
                            yield frame;
                        }
                    }
                    WatchEvent::Push(Err(broadcast::error::RecvError::Closed)) => {
                        Err(Status::unavailable("the coordinator chat service is no longer running"))?;
                    }
                }
            }
        };
        // Deliver finite catch-up replay with backpressure so a replay larger
        // than `B_stream` never puts a healthy reader into a reconnect loop.
        // Only live pushes go through the bounded shedding buffer.
        let buffered_live: BoxStream<'static, Result<ConversationFrame, Status>> =
            if let Some(limits) = ClientApiLimits::for_flags(&flags) {
                buffered_stream_with_shutdown(
                    Box::pin(live_stream),
                    limits.stream_buffer_capacity,
                    flags,
                    buffer_shutdown,
                )
            } else {
                Box::pin(live_stream)
            };
        // The watcher guard lives as long as the stream handed to the caller.
        let replay_then_live = catch_up_stream.chain(buffered_live);
        Ok(async_stream::stream! {
            let _watcher = watcher;
            for await item in replay_then_live {
                yield item;
            }
        }
        .boxed())
    }
}

#[tonic::async_trait]
impl coordinator_service_server::CoordinatorService for Coordinators {
    async fn list_instances(
        &self,
        mut request: Request<ListInstancesRequest>,
    ) -> Result<Response<ListInstancesResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let mut instances = self
            .runtime()
            .map_err(|error| *error)?
            .list_instances()
            .await
            .map_err(|error| *error)?;
        if let CallerIdentity::RemotePairedDevice(device) = &caller {
            let own = format!("{DEVICE_INSTANCE_PREFIX}{}", device.device_id);
            let remote_instances = self.runtime().map_err(|error| *error)?.remote_instances_enabled();
            if remote_instances {
                instances.retain(|instance| {
                    instance.instance_id == MAIN_COORDINATOR_INSTANCE_ID || instance.instance_id == own
                });
                if !instances.iter().any(|instance| instance.instance_id == own) {
                    instances.push(InstanceSnapshot {
                        instance_id: own.clone(),
                        generation_id: String::new(),
                        display_name: own,
                        state: CoordinatorChatConnectionState::default(),
                    });
                }
            } else {
                instances.retain(|instance| instance.instance_id == MAIN_COORDINATOR_INSTANCE_ID);
            }
        }
        let runtime = self.runtime().map_err(|error| *error)?;
        let mut out = Vec::with_capacity(instances.len());
        for instance in instances {
            out.push(proto_instance_with_counts(runtime, instance).await);
        }
        Ok(Response::new(ListInstancesResponse { instances: out }))
    }

    async fn ensure_instance(
        &self,
        mut request: Request<EnsureInstanceRequest>,
    ) -> Result<Response<CoordinatorInstance>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let instance_id = self
            .authorized_instance(&caller, &request.into_inner().instance_id)
            .map_err(|error| *error)?;
        let runtime = self.runtime().map_err(|error| *error)?;
        let snapshot = runtime.ensure_instance(&instance_id).await.map_err(|error| *error)?;
        Ok(Response::new(proto_instance_with_counts(runtime, snapshot).await))
    }

    type WatchConversationStream = BoxStream<'static, Result<ConversationFrame, Status>>;

    async fn watch_conversation(
        &self,
        mut request: Request<WatchConversationRequest>,
    ) -> Result<Response<Self::WatchConversationStream>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let gate = RemoteStreamGate::open(&self.auth, caller.clone()).map_err(|error| *error)?;
        let input = request.into_inner();
        let instance_id = self
            .authorized_instance(&caller, &input.instance_id)
            .map_err(|error| *error)?;
        let runtime = self.runtime().map_err(|error| *error)?.clone();
        let flags = self.auth.flags.clone();
        let max_frame_bytes = ClientApiLimits::for_flags(&flags).map(|limits| limits.max_frame_bytes);
        let ctx = WatchContext::builder()
            .gate(gate)
            .flags(flags)
            .maybe_max_frame_bytes(max_frame_bytes)
            .runtime(runtime.clone())
            .instance_id(instance_id.clone())
            .client_view_revision(input.view_revision)
            .build();

        if let Some(service) = runtime.live(&instance_id).await.map_err(|error| *error)? {
            return self
                .conversation_stream_for(service, input.resume_cursor, ctx)
                .await
                .map(Response::new)
                .map_err(|error| *error);
        }

        if instance_id == MAIN_COORDINATOR_INSTANCE_ID
            || !ctx.flags.is_enabled(boss_feature_flags::SECONDARY_IDLE_WATCH_FLAG)
        {
            let service = runtime.live_or_ensure(&instance_id).await.map_err(|error| *error)?;
            return self
                .conversation_stream_for(service, input.resume_cursor, ctx)
                .await
                .map(Response::new)
                .map_err(|error| *error);
        }

        // A reaped secondary has no live ChatService. Keep the watch open in
        // an idle state without spawning a session; SendMessage/EnsureInstance
        // are the operations that create one. Once it exists, attach to its
        // stream (and become a counted watcher) automatically.
        //
        // Idle frames carry no cursor: an empty epoch_id is rejected on resume,
        // and a Snapshot with no items would wipe the client's transcript.
        // iOS applies cursor-less State and CaughtUp without moving its cursor,
        // so it goes live with its history intact.
        let coordinators = self.clone();
        let mut shutdown = self.shutdown.clone();
        let mut ctx = ctx;
        let stream = async_stream::try_stream! {
            let mut view = runtime.chat_view(&instance_id);
            yield idle_frame(&view);
            yield cursorless_frame(conversation_frame::Body::CaughtUp(CaughtUp {}));
            loop {
                let service = loop {
                    if *shutdown.borrow() {
                        return;
                    }
                    ctx.gate.check().map_err(|error| *error)?;
                    match runtime.live(&instance_id).await {
                        Ok(Some(service)) => break service,
                        Ok(None) => {}
                        Err(error) => Err(*error)?,
                    }
                    tokio::select! {
                        _ = shutdown.changed() => return,
                        _ = ctx.gate.interrupted() => {}
                        _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                    }
                    let next = runtime.chat_view(&instance_id);
                    if next.revision != view.revision {
                        view = next;
                        yield idle_frame(&view);
                    }
                };
                ctx.gate.check().map_err(|error| *error)?;
                let mut live = coordinators
                    .conversation_stream_for(service, None, ctx.clone())
                    .await
                    .map_err(|error| *error)?;
                while let Some(item) = live.next().await {
                    yield item?;
                }
                if *shutdown.borrow() {
                    return;
                }
                ctx.gate.check().map_err(|error| *error)?;
                view = runtime.chat_view(&instance_id);
                yield idle_frame(&view);
                yield cursorless_frame(conversation_frame::Body::CaughtUp(CaughtUp {}));
            }
        };
        Ok(Response::new(stream.boxed()))
    }

    async fn send_message(
        &self,
        mut request: Request<SendMessageRequest>,
    ) -> Result<Response<SendMessageResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        let sources = image_sources(input.images, Self::caller_device_id(&caller)).map_err(|error| *error)?;
        let accepted = service
            .send_operator_accepted(
                input.text,
                input.client_message_id.clone(),
                sources,
                Self::caller_device_id(&caller).to_owned(),
            )
            .await
            .map_err(map::map_chat_error)?;
        Ok(Response::new(SendMessageResponse {
            client_message_id: input.client_message_id,
            message_id: accepted.message_id,
            generation_id: accepted.generation_id,
        }))
    }

    async fn upload_chat_image(
        &self,
        mut request: Request<UploadChatImageRequest>,
    ) -> Result<Response<ChatImage>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        let image = input.image.ok_or_else(|| Status::invalid_argument("missing image"))?;
        let stored = service
            .upload_chat_image_for_device(
                Self::caller_device_id(&caller).to_owned(),
                input.client_upload_id,
                image.data,
                image.filename,
            )
            .await
            .map_err(map::map_chat_error)?;
        Ok(Response::new(prompt_chat_image(&stored)))
    }

    type GetChatImageStream = BoxStream<'static, Result<ChatImageChunk, Status>>;

    async fn get_chat_image(
        &self,
        mut request: Request<GetChatImageRequest>,
    ) -> Result<Response<Self::GetChatImageStream>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        if !is_safe_image_id(&input.image_id) {
            return Err(Status::invalid_argument("invalid image_id"));
        }
        if input.generation_id.trim().is_empty() {
            return Err(Status::invalid_argument("generation_id is required"));
        }
        let instance_id = self
            .authorized_instance(&caller, &input.instance_id)
            .map_err(|error| *error)?;
        let (bytes, image) = self
            .runtime()
            .map_err(|error| *error)?
            .read_generation_image(&instance_id, &input.generation_id, &input.image_id)
            .await
            .map_err(|error| *error)?;
        let meta = prompt_chat_image(&image);
        let stream = async_stream::try_stream! {
            if bytes.is_empty() {
                yield ChatImageChunk {
                    image: Some(meta),
                    offset: 0,
                    data: Vec::new(),
                    eof: true,
                };
            } else {
                let mut offset = 0usize;
                while offset < bytes.len() {
                    let end = (offset + IMAGE_CHUNK).min(bytes.len());
                    yield ChatImageChunk {
                        image: if offset == 0 { Some(meta.clone()) } else { None },
                        offset: offset as u64,
                        data: bytes[offset..end].to_vec(),
                        eof: end == bytes.len(),
                    };
                    offset = end;
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn answer_permission(
        &self,
        mut request: Request<AnswerPermissionRequest>,
    ) -> Result<Response<Empty>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .require_live(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        require_generation(&service, &input.generation_id).map_err(|error| *error)?;
        service
            .answer_permission(&input.request_id, &input.option_id)
            .await
            .map_err(map::map_chat_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn set_conversation_cleared(
        &self,
        mut request: Request<SetConversationClearedRequest>,
    ) -> Result<Response<SetConversationClearedResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let instance_id = self
            .authorized_instance(&caller, &input.instance_id)
            .map_err(|error| *error)?;
        let view = self
            .runtime()
            .map_err(|error| *error)?
            .set_chat_cleared(&instance_id, input.cleared)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(SetConversationClearedResponse {
            cleared: view.cleared(),
            view_revision: view.revision,
        }))
    }

    async fn cancel_turn(&self, mut request: Request<CancelTurnRequest>) -> Result<Response<Empty>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .require_live(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        require_generation(&service, &input.generation_id).map_err(|error| *error)?;
        service.cancel_turn().await.map_err(map::map_chat_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn stop_turn(&self, mut request: Request<StopTurnRequest>) -> Result<Response<StopTurnResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .require_live(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        require_generation(&service, &input.generation_id).map_err(|error| *error)?;
        let outcome = service.cancel().await.map_err(map::map_chat_error)?;
        Ok(Response::new(StopTurnResponse {
            cancelled_turn: outcome.cancelled_turn,
            returned_to_composer: outcome
                .returned_to_composer
                .into_iter()
                .map(map::returned_draft)
                .collect(),
        }))
    }

    async fn recreate_instance(
        &self,
        mut request: Request<RecreateInstanceRequest>,
    ) -> Result<Response<CoordinatorInstance>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let instance_id = self
            .authorized_instance(&caller, &input.instance_id)
            .map_err(|error| *error)?;
        let runtime = self.runtime().map_err(|error| *error)?;
        let snapshot = runtime
            .recreate(&instance_id, &input.expected_generation_id)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(proto_instance_with_counts(runtime, snapshot).await))
    }

    async fn list_history(
        &self,
        mut request: Request<ListHistoryRequest>,
    ) -> Result<Response<ListHistoryResponse>, Status> {
        let caller = self.auth.authorize_operator(&mut request).map_err(|error| *error)?;
        let input = request.into_inner();
        let instance_ids = history_instance_ids(self, &caller, &input.instance_id).map_err(|error| *error)?;
        let product = input.product_id.clone();
        let device_id = Self::caller_device_id(&caller);
        let token_instance = input.instance_id.as_str();
        let before = decode_history_token(
            &input.page_token,
            token_instance,
            product.as_deref().unwrap_or(""),
            device_id,
        )
        .map_err(|error| *error)?;
        let page = self
            .runtime()
            .map_err(|error| *error)?
            .list_history(
                instance_ids.as_deref(),
                product.as_deref(),
                input.page_size,
                before.as_ref(),
            )
            .await
            .map_err(|error| *error)?;
        let (entries, next_cursor) = map::history_entries(page);
        let next_page_token = if next_cursor.is_empty() {
            String::new()
        } else {
            encode_history_token(
                token_instance,
                product.as_deref().unwrap_or(""),
                device_id,
                &next_cursor,
            )
        };
        Ok(Response::new(ListHistoryResponse {
            entries,
            next_page_token,
        }))
    }
}

fn proto_instance(snapshot: InstanceSnapshot) -> CoordinatorInstance {
    CoordinatorInstance {
        instance_id: snapshot.instance_id,
        generation_id: snapshot.generation_id,
        display_name: snapshot.display_name,
        state: Some(map::conversation_state(&snapshot.state)),
    }
}

async fn proto_instance_with_counts(
    runtime: &Arc<dyn CoordinatorRuntime>,
    snapshot: InstanceSnapshot,
) -> CoordinatorInstance {
    let mut instance = proto_instance(snapshot);
    if let Ok(Some(service)) = runtime.live(&instance.instance_id).await
        && let Ok(entries) = service.agent_lifecycle().await
        && let Some(state) = &mut instance.state
    {
        map::stamp_running_agent_counts(state, map::RunningAgentTracker::from_lifecycle(entries).counts());
    }
    instance
}

fn require_generation(service: &ChatService, generation_id: &str) -> Result<(), Box<Status>> {
    if service.generation_id() == generation_id {
        Ok(())
    } else {
        Err(Status::failed_precondition("generation_id does not match the live coordinator instance").into())
    }
}

fn resolve_instance_id(caller: &CallerIdentity, requested: &str) -> Result<String, Box<Status>> {
    let instance_id = parse_instance_id(requested)?;
    match caller {
        CallerIdentity::LocalUnix {
            peer_class: LocalPeerClass::Operator,
            ..
        } => Ok(instance_id),
        CallerIdentity::RemotePairedDevice(device) => {
            let own = format!("{DEVICE_INSTANCE_PREFIX}{}", device.device_id);
            if instance_id == MAIN_COORDINATOR_INSTANCE_ID || instance_id == own {
                Ok(instance_id)
            } else {
                Err(Status::permission_denied("this device cannot use that coordinator instance").into())
            }
        }
        _ => Err(Status::permission_denied("operator access required").into()),
    }
}

fn parse_instance_id(raw: &str) -> Result<String, Box<Status>> {
    CoordinatorInstanceId::parse(raw)
        .map(|id| id.as_id_string())
        .map_err(|error| Status::invalid_argument(error.to_string()).into())
}

fn history_instance_ids(
    coordinators: &Coordinators,
    caller: &CallerIdentity,
    requested: &str,
) -> Result<Option<Vec<String>>, Box<Status>> {
    if !requested.is_empty() {
        return Ok(Some(vec![coordinators.authorized_instance(caller, requested)?]));
    }
    match caller {
        CallerIdentity::RemotePairedDevice(device) => {
            let mut ids = vec![MAIN_COORDINATOR_INSTANCE_ID.to_owned()];
            if coordinators.runtime()?.remote_instances_enabled() {
                ids.push(format!("{DEVICE_INSTANCE_PREFIX}{}", device.device_id));
            }
            Ok(Some(ids))
        }
        _ => Ok(None),
    }
}

fn image_sources(images: Vec<ChatImageInput>, device_id: &str) -> Result<Vec<ImageSource>, Box<Status>> {
    images
        .into_iter()
        .map(|input| match input.source {
            Some(chat_image_input::Source::InlineImage(image)) => Ok(ImageSource::Bytes {
                data: image.data,
                mime_type: image.mime_type,
                filename: image.filename,
            }),
            Some(chat_image_input::Source::UploadedImageId(id)) => {
                if !is_safe_image_id(&id) {
                    return Err(Status::invalid_argument("invalid uploaded_image_id").into());
                }
                if !uploaded_image_belongs_to_device(&id, device_id) {
                    return Err(Status::permission_denied("uploaded_image_id is not owned by this device").into());
                }
                Ok(ImageSource::Stored { image_id: id })
            }
            None => Err(Status::invalid_argument("missing image.source").into()),
        })
        .collect()
}

async fn catch_up_frames(
    service: &ChatService,
    resume: Option<Cursor>,
    ctx: &WatchContext,
    view: &CoordinatorChatView,
) -> Result<
    (
        Vec<ConversationFrame>,
        map::RunningAgentTracker,
        CoordinatorChatConnectionState,
    ),
    Box<Status>,
> {
    let reason = match resume {
        None => ResetReason::Unspecified,
        Some(cursor) if cursor.epoch_id != service.generation_id() => ResetReason::EpochChanged,
        // A replay cannot take items away, so a changed view needs a reset.
        Some(_) if ctx.client_view_revision != view.revision => ResetReason::CursorExpired,
        Some(cursor) => {
            return replay_frames(
                service,
                cursor.seq,
                view,
                ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG),
            )
            .await;
        }
    };
    catch_up_snapshot(
        service,
        reason,
        ctx.max_frame_bytes,
        view,
        ctx.flags.is_enabled(boss_feature_flags::CLIENT_AGENT_ROSTER_FLAG),
    )
    .await
}

fn stamp_view(mut state: ConversationState, view: &CoordinatorChatView) -> ConversationState {
    state.cleared = view.cleared();
    state.view_revision = view.revision;
    state
}

/// State of a conversation with no live session.
fn idle_frame(view: &CoordinatorChatView) -> ConversationFrame {
    let mut state = ConversationState {
        phase: ConversationPhase::Idle as i32,
        ..ConversationState::default()
    };
    map::stamp_running_agent_counts(&mut state, map::RunningAgentCounts::default());
    cursorless_frame(conversation_frame::Body::State(stamp_view(state, view)))
}

/// Keep `ConversationSnapshot` frames below tonic's finite encode limit. The
/// snapshot is a live-view optimization, not the durable archive: older turns
/// remain available through `ListHistory`, so the oldest items are dropped
/// first when a long-lived conversation outgrows `M_frame`.
fn trim_snapshot_to_budget(mut snapshot: ConversationSnapshot, max_frame_bytes: usize) -> ConversationSnapshot {
    let budget = max_frame_bytes.saturating_sub(64 * 1024);
    if snapshot.encoded_len() <= budget {
        return snapshot;
    }

    // Drop an oversized in-progress prefix rather than truncating it: later
    // deltas carry offsets into the full text, and a shortened prefix would
    // force the client to reopen. Resume replay sends the untrimmed text. A
    // small one stays and older items make room for it.
    let state_bytes = snapshot.state.as_ref().map_or(0, Message::encoded_len);
    if snapshot.in_progress.as_ref().is_some_and(|in_progress| {
        let bytes = in_progress.encoded_len();
        bytes > 1024 * 1024 || bytes.saturating_add(state_bytes).saturating_add(64) > budget
    }) {
        snapshot.in_progress = None;
    }
    if snapshot.encoded_len() <= budget {
        return snapshot;
    }

    let original_count = snapshot.items.len();
    let items = std::mem::take(&mut snapshot.items);
    let mut total = snapshot.encoded_len();
    let mut kept = Vec::new();
    for item in items.into_iter().rev() {
        let mut item = item;
        let mut item_bytes = item.encoded_len().saturating_add(16);
        if item_bytes > budget {
            truncate_item_to_fit(&mut item, budget);
            item_bytes = item.encoded_len().saturating_add(16);
            if item_bytes > budget {
                continue;
            }
        }
        if total.saturating_add(item_bytes) > budget {
            break;
        }
        total += item_bytes;
        kept.push(item);
    }
    kept.reverse();
    snapshot.items = kept;

    // Defend against pathological state strings. Dropping state is preferable
    // to returning a frame tonic cannot encode.
    if snapshot.encoded_len() > budget {
        snapshot.in_progress = None;
        if let Some(state) = &mut snapshot.state {
            state.failure_message.clear();
            state.model.clear();
            state.agent_name.clear();
        }
    }
    while snapshot.encoded_len() > budget && !snapshot.items.is_empty() {
        snapshot.items.remove(0);
    }
    if snapshot.encoded_len() > max_frame_bytes {
        snapshot.state = None;
        snapshot.in_progress = None;
    }

    tracing::warn!(
        original_items = original_count,
        retained_items = snapshot.items.len(),
        encoded_bytes = snapshot.encoded_len(),
        max_frame_bytes,
        "trimmed oversized conversation snapshot; older turns remain available through ListHistory"
    );
    snapshot
}

/// Keep an oversized item in the snapshot as a truncated placeholder so the
/// client does not see a hole in history. Identity (`id` / `seq`) is preserved
/// so ListHistory paging from this item still lands on the full turn.
fn truncate_item_to_fit(item: &mut ChatItem, budget: usize) {
    const PLACEHOLDER: &str = "[truncated: too large for snapshot]";
    if item.encoded_len().saturating_add(16) <= budget {
        return;
    }
    match &mut item.body {
        Some(chat_item::Body::Message(message)) => {
            message.text = PLACEHOLDER.to_owned();
        }
        _ => {
            item.body = Some(chat_item::Body::Message(ChatMessage {
                role: MessageRole::Unspecified as i32,
                text: PLACEHOLDER.to_owned(),
                client_message_id: None,
                images: Vec::new(),
                sender: None,
            }));
            return;
        }
    }
    if item.encoded_len().saturating_add(16) <= budget {
        return;
    }
    if let Some(chat_item::Body::Message(message)) = &mut item.body {
        message.text.clear();
        message.images.clear();
    }
}

async fn catch_up_snapshot(
    service: &ChatService,
    reset_reason: ResetReason,
    max_frame_bytes: Option<usize>,
    view: &CoordinatorChatView,
    roster_enabled: bool,
) -> Result<
    (
        Vec<ConversationFrame>,
        map::RunningAgentTracker,
        CoordinatorChatConnectionState,
    ),
    Box<Status>,
> {
    let mut fetch = service.fetch(0).await.map_err(map::map_chat_error)?;
    let epoch = service.generation_id().to_owned();
    // Compute running-agent counts from the whole live conversation before
    // applying the clear view or snapshot size trimming.
    let mut tracker = map::RunningAgentTracker::from_items(&fetch.items);
    let last_state = fetch.state.clone();
    view.retain(&mut fetch.items);
    // Counts and running agents cover the whole conversation, but a cleared
    // transcript must not leave finished agents in the roster.
    let visible_item_ids: HashSet<String> = fetch.items.iter().map(|item| item.id.clone()).collect();
    tracker.hide_finished_from_roster(&visible_item_ids);
    let (mut snapshot, watermark) = map::snapshot(*fetch, reset_reason);
    snapshot.state = snapshot.state.map(|mut state| {
        tracker.stamp(&mut state, roster_enabled);
        stamp_view(state, view)
    });
    if let Some(max_frame_bytes) = max_frame_bytes {
        snapshot = trim_snapshot_to_budget(snapshot, max_frame_bytes);
    }
    Ok((
        vec![
            frame(&epoch, watermark, conversation_frame::Body::Snapshot(snapshot)),
            frame(&epoch, watermark, conversation_frame::Body::CaughtUp(CaughtUp {})),
        ],
        tracker,
        last_state,
    ))
}

async fn replay_frames(
    service: &ChatService,
    after_seq: u64,
    view: &CoordinatorChatView,
    roster_enabled: bool,
) -> Result<
    (
        Vec<ConversationFrame>,
        map::RunningAgentTracker,
        CoordinatorChatConnectionState,
    ),
    Box<Status>,
> {
    // Resume from seq N must still emit sibling frames that share N, so fetch
    // includes items at N (`updated_seq > N-1`). Clients upsert by item id.
    let fetch = service
        .fetch(after_seq.saturating_sub(1))
        .await
        .map_err(map::map_chat_error)?;
    let lifecycle = service.agent_lifecycle().await.map_err(map::map_chat_error)?;
    let mut tracker = map::RunningAgentTracker::from_lifecycle(lifecycle);
    let epoch = service.generation_id().to_owned();
    let mut watermark = after_seq.max(fetch.last_seq);
    let mut frames = Vec::new();
    let last_state = fetch.state.clone();
    let in_progress = fetch.in_progress.clone();
    let mut items = order_items_for_replay(fetch.items);
    view.retain(&mut items);
    let visible_item_ids: HashSet<String> = items.iter().map(|item| item.id.clone()).collect();
    tracker.hide_finished_from_roster(&visible_item_ids);
    for item in items {
        watermark = watermark.max(item.updated_seq);
        if let Some(chat_item) = map::chat_item(item) {
            frames.push(frame(
                &epoch,
                chat_item.updated_seq,
                conversation_frame::Body::Item(chat_item),
            ));
        }
    }
    let mut state = map::conversation_state(&last_state);
    tracker.stamp(&mut state, roster_enabled);
    frames.push(frame(
        &epoch,
        watermark,
        conversation_frame::Body::State(stamp_view(state, view)),
    ));
    if let Some(in_progress) = in_progress {
        watermark = watermark.max(in_progress.updated_seq);
        frames.push(frame(
            &epoch,
            watermark,
            conversation_frame::Body::InProgress(map::in_progress(&in_progress)),
        ));
    }
    frames.push(frame(
        &epoch,
        watermark,
        conversation_frame::Body::CaughtUp(CaughtUp {}),
    ));
    Ok((frames, tracker, last_state))
}

#[derive(Default)]
struct LiveDedupe {
    seen_items: HashSet<(String, u64)>,
    delivered: HashMap<String, usize>,
    last_seq: u64,
}

impl LiveDedupe {
    fn observe_frame(&mut self, frame: &ConversationFrame) {
        if let Some(cursor) = &frame.cursor {
            self.last_seq = self.last_seq.max(cursor.seq);
        }
        match &frame.body {
            Some(conversation_frame::Body::Snapshot(snapshot)) => {
                for item in &snapshot.items {
                    self.mark_item(item);
                }
                if let Some(in_progress) = &snapshot.in_progress {
                    self.delivered
                        .insert(in_progress.item_id.clone(), in_progress.text.len());
                }
            }
            Some(conversation_frame::Body::Item(item)) => self.mark_item(item),
            Some(conversation_frame::Body::InProgress(in_progress)) => {
                self.delivered
                    .insert(in_progress.item_id.clone(), in_progress.text.len());
            }
            Some(conversation_frame::Body::Delta(delta)) => {
                let end = delta.offset as usize + delta.text.len();
                self.delivered
                    .entry(delta.item_id.clone())
                    .and_modify(|n| *n = (*n).max(end))
                    .or_insert(end);
            }
            _ => {}
        }
    }

    fn mark_item(&mut self, item: &ChatItem) {
        self.seen_items.insert((item.id.clone(), item.updated_seq));
        if let Some(chat_item::Body::Message(message)) = &item.body {
            self.delivered.insert(item.id.clone(), message.text.len());
        }
    }
}

fn hidden(update: &CoordinatorChatTopicUpdate, view: &CoordinatorChatView) -> bool {
    matches!(update, CoordinatorChatTopicUpdate::Item { item } if !view.shows(&item.id, item.ts_ms))
}

fn live_frame(epoch: &str, push: ChatPush, dedupe: &mut LiveDedupe) -> Option<ConversationFrame> {
    if push.generation != epoch {
        return None;
    }
    match push.update {
        CoordinatorChatTopicUpdate::Item { item } => {
            let seq = item.updated_seq;
            if !dedupe.seen_items.insert((item.id.clone(), seq)) {
                return None;
            }
            let chat_item = map::chat_item(item)?;
            if let Some(chat_item::Body::Message(message)) = &chat_item.body {
                dedupe.delivered.insert(chat_item.id.clone(), message.text.len());
            }
            dedupe.last_seq = dedupe.last_seq.max(seq);
            Some(frame(epoch, seq, conversation_frame::Body::Item(chat_item)))
        }
        CoordinatorChatTopicUpdate::Delta { mut delta } => {
            let delivered = dedupe.delivered.get(&delta.item_id).copied().unwrap_or(0);
            let start = delta.offset;
            let end = start + delta.text.len();
            if end <= delivered {
                return None;
            }
            if start < delivered {
                let skip = utf8_skip(&delta.text, delivered - start);
                if skip >= delta.text.len() {
                    return None;
                }
                delta.offset += skip;
                delta.text = delta.text[skip..].to_string();
            }
            let new_end = delta.offset + delta.text.len();
            dedupe.delivered.insert(delta.item_id.clone(), new_end);
            dedupe.last_seq = dedupe.last_seq.max(delta.seq);
            Some(frame(
                epoch,
                delta.seq,
                conversation_frame::Body::Delta(map::delta(&delta)),
            ))
        }
        CoordinatorChatTopicUpdate::State { state } => Some(frame(
            epoch,
            dedupe.last_seq,
            conversation_frame::Body::State(map::conversation_state(&state)),
        )),
        CoordinatorChatTopicUpdate::Threads { .. } | CoordinatorChatTopicUpdate::ClearState { .. } => None,
    }
}

fn utf8_skip(text: &str, skip: usize) -> usize {
    if skip == 0 {
        return 0;
    }
    if skip >= text.len() {
        return text.len();
    }
    (skip..=text.len())
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(text.len())
}

fn order_items_for_replay(
    mut items: Vec<boss_protocol::CoordinatorChatItem>,
) -> Vec<boss_protocol::CoordinatorChatItem> {
    items.sort_by(|left, right| {
        left.updated_seq
            .cmp(&right.updated_seq)
            .then(left.seq.cmp(&right.seq))
            .then(left.id.cmp(&right.id))
    });
    items
}

fn frame(epoch_id: &str, seq: u64, body: conversation_frame::Body) -> ConversationFrame {
    ConversationFrame {
        cursor: Some(Cursor {
            epoch_id: epoch_id.to_owned(),
            seq,
        }),
        body: Some(body),
    }
}

fn cursorless_frame(body: conversation_frame::Body) -> ConversationFrame {
    ConversationFrame {
        cursor: None,
        body: Some(body),
    }
}

fn encode_token_field(value: &str) -> String {
    value.replace('%', "%25").replace(':', "%3A")
}

fn decode_token_field(value: &str) -> String {
    value.replace("%3A", ":").replace("%25", "%")
}

pub(crate) fn encode_history_token(instance_id: &str, product_id: &str, device_id: &str, cursor: &str) -> String {
    format!(
        "v2:{}:{}:{}:{cursor}",
        encode_token_field(instance_id),
        encode_token_field(product_id),
        encode_token_field(device_id)
    )
}

fn decode_history_token(
    token: &str,
    instance_id: &str,
    product_id: &str,
    device_id: &str,
) -> Result<Option<CoordinatorHistoryCursor>, Box<Status>> {
    if token.is_empty() {
        return Ok(None);
    }
    let mut parts = token.splitn(5, ':');
    let (Some("v2"), Some(enc_instance), Some(enc_product), Some(enc_device), Some(cursor)) =
        (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Status::invalid_argument("invalid history page token").into());
    };
    if decode_token_field(enc_instance) != instance_id
        || decode_token_field(enc_product) != product_id
        || decode_token_field(enc_device) != device_id
    {
        return Err(Status::invalid_argument("page token does not match these history filters").into());
    }
    CoordinatorHistoryCursor::parse(cursor)
        .map(Some)
        .map_err(Status::invalid_argument)
        .map_err(Box::new)
}

pub(crate) async fn stop_revoked_device(runtime: &Arc<dyn CoordinatorRuntime>, device_id: &str) {
    let instance_id = format!("{DEVICE_INSTANCE_PREFIX}{device_id}");
    if let Err(error) = runtime.stop_instance(&instance_id).await {
        tracing::warn!(device_id, %error, "revoked device coordinator teardown failed");
    }
}

pub(crate) async fn reconcile_revoked_device_instances(
    runtime: &Arc<dyn CoordinatorRuntime>,
    auth: &boss_client_auth::ClientAuthStore,
) {
    let devices = match auth.list_devices(true) {
        Ok(devices) => devices,
        Err(error) => {
            tracing::warn!(%error, "could not list paired devices while reconciling lagged revocations");
            return;
        }
    };
    for device in devices {
        if device.revoked_at.is_some() {
            stop_revoked_device(runtime, &device.device_id).await;
        }
    }
}

/// Bounds a server stream's outbound buffer to `capacity` frames (`B_stream`).
/// When a slow subscriber lets the buffer fill while `client_api_limits` is
/// still enabled, the producer terminates the stream with
/// `Status::resource_exhausted` so the caller silently reconnects from cursor.
/// If the dropped item was a terminal `Err(status)` (for example device
/// revocation or service shutdown), that status is preserved instead of being
/// replaced with `ResourceExhausted`.
/// If `client_api_limits` is flipped off while the stream is open, sends fall
/// back to awaiting backpressure instead of shedding.
pub fn buffered_stream<T: Send + 'static>(
    source: BoxStream<'static, Result<T, Status>>,
    capacity: usize,
    flags: Arc<boss_feature_flags::FeatureFlagsStore>,
) -> BoxStream<'static, Result<T, Status>> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    buffered_stream_with_shutdown(source, capacity, flags, rx)
}

/// Like [`buffered_stream`], but exits promptly if `shutdown` turns `true`
/// while waiting to send backpressured items with `client_api_limits` off.
pub fn buffered_stream_with_shutdown<T: Send + 'static>(
    mut source: BoxStream<'static, Result<T, Status>>,
    capacity: usize,
    flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> BoxStream<'static, Result<T, Status>> {
    let (tx, mut rx) = mpsc::channel::<Result<T, Status>>(capacity.max(1));
    let overflowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let terminal_error: Arc<std::sync::Mutex<Option<Status>>> = Arc::new(std::sync::Mutex::new(None));
    let overflowed_writer = overflowed.clone();
    let terminal_writer = terminal_error.clone();
    let mut producer_shutdown = shutdown.clone();
    let producer = tokio::spawn(async move {
        loop {
            if *producer_shutdown.borrow() {
                break;
            }
            let next = tokio::select! {
                biased;
                _ = async {
                    loop {
                        if *producer_shutdown.borrow() {
                            return;
                        }
                        if producer_shutdown.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => break,
                _ = tx.closed() => break,
                next = source.next() => next,
            };
            let Some(item) = next else {
                break;
            };
            if flags.is_enabled(boss_feature_flags::CLIENT_API_LIMITS_FLAG) {
                match tx.try_send(item) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(dropped)) => {
                        if let Err(status) = dropped {
                            *terminal_writer.lock().expect("terminal_error lock") = Some(status);
                        }
                        overflowed_writer.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = async {
                        loop {
                            if *producer_shutdown.borrow() {
                                return;
                            }
                            if producer_shutdown.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                        }
                    } => break,
                    sent = tx.send(item) => {
                        if sent.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    let stream = async_stream::stream! {
        loop {
            if *shutdown.borrow() {
                break;
            }
            if overflowed.load(std::sync::atomic::Ordering::Acquire) {
                let _ = producer.await;
                let status = terminal_error
                    .lock()
                    .expect("terminal_error lock")
                    .take()
                    .unwrap_or_else(|| {
                        Status::resource_exhausted("stream outbound buffer exceeded; reconnect from cursor")
                    });
                yield Err(status);
                break;
            }
            let received = tokio::select! {
                biased;
                _ = async {
                    loop {
                        if *shutdown.borrow() {
                            return;
                        }
                        if shutdown.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => break,
                item = rx.recv() => item,
            };
            match received {
                Some(item) => yield item,
                None => {
                    let _ = producer.await;
                    if overflowed.load(std::sync::atomic::Ordering::Acquire) {
                        let status = terminal_error
                            .lock()
                            .expect("terminal_error lock")
                            .take()
                            .unwrap_or_else(|| {
                                Status::resource_exhausted("stream outbound buffer exceeded; reconnect from cursor")
                            });
                        yield Err(status);
                    }
                    break;
                }
            }
        }
    };
    Box::pin(stream)
}

#[cfg(test)]
mod live_frame_tests {
    use super::*;
    use crate::limits::MAX_FRAME_BYTES;
    use boss_protocol::{
        CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageDelta, CoordinatorChatMessageItem,
        CoordinatorChatMessageRole, CoordinatorChatToolCallItem,
    };

    fn message_item(id: &str, seq: u64, text: &str) -> CoordinatorChatItem {
        CoordinatorChatItem {
            id: id.to_owned(),
            seq,
            updated_seq: seq,
            ts_ms: 0,
            kind: CoordinatorChatItemKind::Message(
                CoordinatorChatMessageItem::builder()
                    .role(CoordinatorChatMessageRole::Coordinator)
                    .text(text)
                    .build(),
            ),
        }
    }

    fn tool_item(id: &str, seq: u64) -> CoordinatorChatItem {
        CoordinatorChatItem {
            id: id.to_owned(),
            seq,
            updated_seq: seq,
            ts_ms: 0,
            kind: CoordinatorChatItemKind::ToolCall(
                CoordinatorChatToolCallItem::builder()
                    .tool_call_id(id)
                    .title("run")
                    .build(),
            ),
        }
    }

    fn item_push(item: CoordinatorChatItem) -> ChatPush {
        ChatPush {
            generation: "gen".into(),
            update: CoordinatorChatTopicUpdate::Item { item },
        }
    }

    #[test]
    fn replay_orders_items_by_updated_seq_so_cursors_stay_monotonic() {
        let mut late = tool_item("tool-1", 1);
        late.updated_seq = 5;
        let mut earlier = message_item("msg-2", 2, "later");
        earlier.updated_seq = 3;
        let ordered = order_items_for_replay(vec![late, earlier]);
        assert_eq!(ordered[0].id, "msg-2");
        assert_eq!(ordered[0].updated_seq, 3);
        assert_eq!(ordered[1].id, "tool-1");
        assert_eq!(ordered[1].updated_seq, 5);
    }

    #[test]
    fn live_frame_keeps_sibling_items_that_share_a_seq() {
        let mut dedupe = LiveDedupe::default();
        let first = live_frame("gen", item_push(message_item("msg-7", 7, "hello")), &mut dedupe);
        let second = live_frame("gen", item_push(tool_item("tool-7", 7)), &mut dedupe);
        assert!(matches!(
            first.as_ref().and_then(|frame| frame.body.as_ref()),
            Some(conversation_frame::Body::Item(item)) if item.id == "msg-7"
        ));
        assert!(matches!(
            second.as_ref().and_then(|frame| frame.body.as_ref()),
            Some(conversation_frame::Body::Item(item)) if item.id == "tool-7"
        ));
        let again = live_frame("gen", item_push(message_item("msg-7", 7, "hello")), &mut dedupe);
        assert!(again.is_none());
    }

    #[test]
    fn live_frame_trims_delta_prefix_already_delivered_in_catch_up() {
        let mut dedupe = LiveDedupe::default();
        let snapshot = frame(
            "gen",
            3,
            conversation_frame::Body::Snapshot(ConversationSnapshot {
                items: vec![],
                state: None,
                in_progress: Some(InProgressMessage {
                    item_id: "msg-1".into(),
                    started_seq: 1,
                    updated_seq: 3,
                    role: MessageRole::Coordinator as i32,
                    text: "Hel".into(),
                }),
                reset_reason: ResetReason::Unspecified as i32,
            }),
        );
        dedupe.observe_frame(&snapshot);
        let overlapping = live_frame(
            "gen",
            ChatPush {
                generation: "gen".into(),
                update: CoordinatorChatTopicUpdate::Delta {
                    delta: CoordinatorChatMessageDelta {
                        item_id: "msg-1".into(),
                        seq: 4,
                        offset: 0,
                        text: "Hello".into(),
                    },
                },
            },
            &mut dedupe,
        );
        match overlapping.and_then(|frame| frame.body) {
            Some(conversation_frame::Body::Delta(delta)) => {
                assert_eq!(delta.item_id, "msg-1");
                assert_eq!(delta.offset, 3);
                assert_eq!(delta.text, "lo");
            }
            other => panic!("expected trimmed delta, got {other:?}"),
        }
        let duplicate = live_frame(
            "gen",
            ChatPush {
                generation: "gen".into(),
                update: CoordinatorChatTopicUpdate::Delta {
                    delta: CoordinatorChatMessageDelta {
                        item_id: "msg-1".into(),
                        seq: 4,
                        offset: 0,
                        text: "Hello".into(),
                    },
                },
            },
            &mut dedupe,
        );
        assert!(duplicate.is_none());
    }

    #[test]
    fn roster_survives_snapshot_trimming_and_clear_then_records_completion() {
        use boss_protocol::{
            CoordinatorChatAgentItem, CoordinatorChatAgentLaunchMode, CoordinatorChatAgentStatus, CoordinatorChatItem,
            CoordinatorChatItemKind,
        };
        let mut item = CoordinatorChatItem {
            id: "outside-window".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 10,
            kind: CoordinatorChatItemKind::Agent(
                CoordinatorChatAgentItem::builder()
                    .session_id("child")
                    .name("Check build")
                    .launch_mode(CoordinatorChatAgentLaunchMode::Background)
                    .status(CoordinatorChatAgentStatus::Running)
                    .build(),
            ),
        };
        let mut tracker = map::RunningAgentTracker::from_items(&[item.clone()]);
        let mut state = ConversationState::default();
        tracker.stamp(&mut state, true);
        let newer = ChatItem {
            id: "newer".into(),
            seq: 2,
            updated_seq: 2,
            body: Some(chat_item::Body::Message(ChatMessage {
                text: "x".repeat(80 * 1024),
                ..Default::default()
            })),
            ..Default::default()
        };
        let snapshot = ConversationSnapshot {
            items: vec![
                map::chat_item(item.clone()).unwrap(),
                newer.clone(),
                ChatItem {
                    id: "newest".into(),
                    seq: 3,
                    updated_seq: 3,
                    ..newer
                },
            ],
            state: Some(state),
            ..Default::default()
        };
        let trimmed = trim_snapshot_to_budget(snapshot, 160 * 1024);
        assert!(trimmed.items.iter().all(|item| item.id != "outside-window"));
        let mut state = trimmed.state.unwrap();
        assert_eq!(state.running_background_agent_count, Some(1));
        assert_eq!(state.agent_roster.as_ref().unwrap().items[0].id, "outside-window");
        // A cleared transcript has no items; the lifecycle source still lists the running agent.
        let mut cleared_items = vec![item.clone()];
        let view = CoordinatorChatView {
            point: Some(boss_protocol::CoordinatorChatClearPoint {
                cleared_before_ms: 20,
                kept: vec![],
            }),
            ..Default::default()
        };
        view.retain(&mut cleared_items);
        assert!(cleared_items.is_empty());
        tracker.stamp(&mut state, true);
        assert_eq!(state.running_background_agent_count, Some(1));
        assert_eq!(state.agent_roster.as_ref().unwrap().items.len(), 1);
        item.updated_seq = 3;
        let CoordinatorChatItemKind::Agent(agent) = &mut item.kind else {
            unreachable!()
        };
        agent.status = CoordinatorChatAgentStatus::Completed;
        agent.ended_ts_ms = Some(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        );
        agent.latest_activity = Some("Build passed".into());
        assert!(tracker.observe_item(&item));
        tracker.stamp(&mut state, true);
        assert_eq!(state.running_background_agent_count, Some(0));
        let roster = state.agent_roster.unwrap();
        let Some(chat_item::Body::Activity(activity)) = &roster.items[0].body else {
            panic!("agent")
        };
        assert_eq!(activity.status, "completed");
        assert_eq!(activity.text, "Build passed");
        assert!(activity.ended_ts_ms.is_some());
    }

    #[test]
    fn snapshot_trim_keeps_the_newest_items_within_the_frame_budget() {
        use prost::Message;

        let mut items = Vec::new();
        for seq in 1..=40u64 {
            items.push(ChatItem {
                id: format!("msg-{seq}"),
                seq,
                updated_seq: seq,
                timestamp_ms: 0,
                body: Some(chat_item::Body::Message(ChatMessage {
                    role: MessageRole::Coordinator as i32,
                    text: "x".repeat(1024 * 1024),
                    client_message_id: None,
                    images: Vec::new(),
                    sender: None,
                })),
            });
        }
        let snapshot = ConversationSnapshot {
            items,
            state: Some(ConversationState::default()),
            in_progress: None,
            reset_reason: ResetReason::Unspecified as i32,
        };
        assert!(snapshot.encoded_len() > MAX_FRAME_BYTES);

        let trimmed = trim_snapshot_to_budget(snapshot, MAX_FRAME_BYTES);
        assert!(trimmed.encoded_len() <= MAX_FRAME_BYTES);
        assert!(!trimmed.items.is_empty());
        assert!(trimmed.items.len() < 40);
        assert_eq!(trimmed.items.last().unwrap().id, "msg-40");
        assert!(trimmed.items.first().unwrap().id != "msg-1");
    }

    #[test]
    fn snapshot_trim_keeps_a_truncated_placeholder_for_an_item_that_cannot_fit() {
        let small = |seq: u64, text: &str| ChatItem {
            id: format!("msg-{seq}"),
            seq,
            updated_seq: seq,
            timestamp_ms: 0,
            body: Some(chat_item::Body::Message(ChatMessage {
                role: MessageRole::Coordinator as i32,
                text: text.to_owned(),
                client_message_id: None,
                images: Vec::new(),
                sender: None,
            })),
        };
        let snapshot = ConversationSnapshot {
            items: vec![
                small(1, "older"),
                ChatItem {
                    id: "huge".into(),
                    seq: 2,
                    updated_seq: 2,
                    timestamp_ms: 0,
                    body: Some(chat_item::Body::Message(ChatMessage {
                        role: MessageRole::Coordinator as i32,
                        text: "x".repeat(MAX_FRAME_BYTES + 1),
                        client_message_id: None,
                        images: Vec::new(),
                        sender: None,
                    })),
                },
                small(3, "newest"),
            ],
            state: Some(ConversationState::default()),
            in_progress: None,
            reset_reason: ResetReason::Unspecified as i32,
        };

        let trimmed = trim_snapshot_to_budget(snapshot, MAX_FRAME_BYTES);
        let ids: Vec<_> = trimmed.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["msg-1", "huge", "msg-3"]);
        match &trimmed.items[1].body {
            Some(chat_item::Body::Message(message)) => {
                assert!(message.text.len() < MAX_FRAME_BYTES);
                assert_ne!(message.text.len(), MAX_FRAME_BYTES + 1);
            }
            other => panic!("expected a truncated message placeholder, got {other:?}"),
        }
        assert!(trimmed.encoded_len() <= MAX_FRAME_BYTES);
    }

    #[test]
    fn snapshot_trim_drops_oversized_in_progress_instead_of_truncating_it() {
        let snapshot = ConversationSnapshot {
            items: vec![ChatItem {
                id: "msg-1".into(),
                seq: 1,
                updated_seq: 1,
                timestamp_ms: 0,
                body: Some(chat_item::Body::Message(ChatMessage {
                    role: MessageRole::Coordinator as i32,
                    text: "ok".into(),
                    client_message_id: None,
                    images: Vec::new(),
                    sender: None,
                })),
            }],
            state: Some(ConversationState::default()),
            in_progress: Some(InProgressMessage {
                item_id: "msg-2".into(),
                started_seq: 2,
                updated_seq: 3,
                role: MessageRole::Coordinator as i32,
                text: "x".repeat(MAX_FRAME_BYTES),
            }),
            reset_reason: ResetReason::Unspecified as i32,
        };
        let trimmed = trim_snapshot_to_budget(snapshot, MAX_FRAME_BYTES);
        assert!(trimmed.in_progress.is_none());
        assert_eq!(trimmed.items.len(), 1);
        assert!(trimmed.encoded_len() <= MAX_FRAME_BYTES);
    }

    #[test]
    fn snapshot_trim_drops_older_items_before_a_small_in_progress() {
        let items = (1..=8u64)
            .map(|seq| ChatItem {
                id: format!("msg-{seq}"),
                seq,
                updated_seq: seq,
                timestamp_ms: 0,
                body: Some(chat_item::Body::Message(ChatMessage {
                    role: MessageRole::Coordinator as i32,
                    text: "x".repeat(MAX_FRAME_BYTES / 4),
                    client_message_id: None,
                    images: Vec::new(),
                    sender: None,
                })),
            })
            .collect();
        let snapshot = ConversationSnapshot {
            items,
            state: Some(ConversationState::default()),
            in_progress: Some(InProgressMessage {
                item_id: "msg-9".into(),
                started_seq: 9,
                updated_seq: 9,
                role: MessageRole::Coordinator as i32,
                text: "still typing".into(),
            }),
            reset_reason: ResetReason::Unspecified as i32,
        };

        let trimmed = trim_snapshot_to_budget(snapshot, MAX_FRAME_BYTES);
        assert_eq!(trimmed.in_progress.unwrap().text, "still typing");
        assert_eq!(trimmed.items.last().unwrap().id, "msg-8");
    }

    #[test]
    fn history_page_tokens_are_bound_to_the_authenticated_device() {
        let token = encode_history_token("main", "", "phone", "1000:1:uid");
        assert!(token.starts_with("v2:"));
        let decoded = decode_history_token(&token, "main", "", "phone").unwrap();
        assert!(decoded.is_some());
        assert!(decode_history_token(&token, "main", "", "tablet").is_err());
        assert!(decode_history_token(&token, "main", "", "").is_err());
    }
}
