//! Coordinator chat RPCs over a process-local [`CoordinatorRuntime`].

use std::sync::Arc;

use boss_engine_coordinator_chat::{ChatPush, ChatService, ImageSource, is_safe_image_id};
use boss_protocol::{
    CoordinatorChatConnectionState, CoordinatorChatHistoryPage, CoordinatorChatItemKind, CoordinatorChatTopicUpdate,
};
use boss_protocol_client::{Validate, v1::*};
use boss_work_db::{CoordinatorHistoryCursor, MAIN_COORDINATOR_INSTANCE_ID};
use futures::stream::BoxStream;
use tokio::sync::broadcast;
use tonic::{Request, Response, Status};

use crate::auth_interceptor::{CallerIdentity, ClientAuthInterceptor, LocalPeerClass};
use crate::coordinator_mapping::{self as map, prompt_chat_image};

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
    async fn recreate(&self, instance_id: &str, expected_generation_id: &str) -> Result<InstanceSnapshot, Box<Status>>;
    async fn stop_instance(&self, instance_id: &str) -> Result<(), Box<Status>>;
    async fn list_history(
        &self,
        instance_id: Option<&str>,
        product_id: Option<&str>,
        page_size: u32,
        before: Option<&CoordinatorHistoryCursor>,
    ) -> Result<CoordinatorChatHistoryPage, Box<Status>>;
}

#[derive(Clone)]
pub struct Coordinators {
    pub auth: ClientAuthInterceptor,
    pub runtime: Option<Arc<dyn CoordinatorRuntime>>,
    pub shutdown: tokio::sync::watch::Receiver<bool>,
}

const IMAGE_CHUNK: usize = 64 * 1024;
const DEVICE_PREFIX: &str = "device:";

enum WatchEvent {
    Shutdown,
    Interrupt,
    Push(Result<Box<ChatPush>, broadcast::error::RecvError>),
}

impl Coordinators {
    fn runtime(&self) -> Result<&Arc<dyn CoordinatorRuntime>, Box<Status>> {
        self.runtime
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("coordinator runtime is not configured").into())
    }

    async fn authorize(&self, request: &mut Request<impl Validate>) -> Result<CallerIdentity, Box<Status>> {
        let caller = self.auth.authorize(request, false, false)?;
        caller.require_operator()?;
        request
            .get_ref()
            .validate()
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if matches!(caller, CallerIdentity::RemotePairedDevice(_)) {
            self.auth.network_watch()?;
        }
        Ok(caller)
    }

    async fn live_for(&self, caller: &CallerIdentity, instance_id: &str) -> Result<ChatService, Box<Status>> {
        let instance_id = resolve_instance_id(caller, instance_id)?;
        self.runtime()?.live_or_ensure(&instance_id).await
    }
}

#[tonic::async_trait]
impl coordinator_service_server::CoordinatorService for Coordinators {
    async fn list_instances(
        &self,
        mut request: Request<ListInstancesRequest>,
    ) -> Result<Response<ListInstancesResponse>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let mut instances = self
            .runtime()
            .map_err(|error| *error)?
            .list_instances()
            .await
            .map_err(|error| *error)?;
        if let CallerIdentity::RemotePairedDevice(device) = &caller {
            let own = format!("{DEVICE_PREFIX}{}", device.device_id);
            instances
                .retain(|instance| instance.instance_id == MAIN_COORDINATOR_INSTANCE_ID || instance.instance_id == own);
            if !instances.iter().any(|instance| instance.instance_id == own) {
                instances.push(InstanceSnapshot {
                    instance_id: own.clone(),
                    generation_id: String::new(),
                    display_name: own,
                    state: CoordinatorChatConnectionState::default(),
                });
            }
        }
        Ok(Response::new(ListInstancesResponse {
            instances: instances.into_iter().map(proto_instance).collect(),
        }))
    }

    async fn ensure_instance(
        &self,
        mut request: Request<EnsureInstanceRequest>,
    ) -> Result<Response<CoordinatorInstance>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let instance_id = resolve_instance_id(&caller, &request.into_inner().instance_id).map_err(|error| *error)?;
        let snapshot = self
            .runtime()
            .map_err(|error| *error)?
            .ensure_instance(&instance_id)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(proto_instance(snapshot)))
    }

    type WatchConversationStream = BoxStream<'static, Result<ConversationFrame, Status>>;

    async fn watch_conversation(
        &self,
        mut request: Request<WatchConversationRequest>,
    ) -> Result<Response<Self::WatchConversationStream>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let mut network = if matches!(caller, CallerIdentity::RemotePairedDevice(_)) {
            Some(self.auth.network_watch().map_err(|error| *error)?)
        } else {
            None
        };
        let generation = network.as_ref().map(|rx| rx.borrow().1);
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        let mut pushes = service.subscribe();
        let catch_up = catch_up_frames(&service, input.resume_cursor)
            .await
            .map_err(|error| *error)?;
        let mut shutdown = self.shutdown.clone();
        let stream = async_stream::try_stream! {
            let mut watermark = 0u64;
            for frame in catch_up {
                if let Some(cursor) = &frame.cursor {
                    watermark = watermark.max(cursor.seq);
                }
                yield frame;
            }
            loop {
                if *shutdown.borrow() {
                    break;
                }
                if let Some(rx) = &network {
                    let current = *rx.borrow();
                    if !current.0 || Some(current.1) != generation {
                        Err(Status::unavailable("remote client API disabled"))?;
                    }
                }
                if let CallerIdentity::RemotePairedDevice(device) = &caller
                    && (*device.revocation_rx.borrow() || device.revocation_rx.has_changed().is_err())
                {
                    Err(Status::unauthenticated("device revoked"))?;
                }
                let event = tokio::select! {
                    biased;
                    _ = shutdown.changed() => WatchEvent::Shutdown,
                    _ = async {
                        match &mut network {
                            Some(rx) => { let _ = rx.changed().await; }
                            None => std::future::pending().await,
                        }
                    } => WatchEvent::Interrupt,
                    _ = async {
                        match &caller {
                            CallerIdentity::RemotePairedDevice(device) => {
                                let mut rx = device.revocation_rx.clone();
                                let _ = rx.changed().await;
                            }
                            _ => std::future::pending().await,
                        }
                    } => WatchEvent::Interrupt,
                    push = pushes.recv() => WatchEvent::Push(push.map(Box::new)),
                };
                match event {
                    WatchEvent::Shutdown => break,
                    WatchEvent::Interrupt => {}
                    WatchEvent::Push(Ok(push)) => {
                        if let Some(frame) = live_frame(&service, *push, watermark) {
                            if let Some(cursor) = &frame.cursor {
                                watermark = watermark.max(cursor.seq);
                            }
                            yield frame;
                        }
                    }
                    WatchEvent::Push(Err(broadcast::error::RecvError::Lagged(_))) => {
                        let frames = catch_up_snapshot(&service, ResetReason::CursorExpired)
                            .await
                            .map_err(|error| *error)?;
                        for frame in frames {
                            if let Some(cursor) = &frame.cursor {
                                watermark = watermark.max(cursor.seq);
                            }
                            yield frame;
                        }
                    }
                    WatchEvent::Push(Err(broadcast::error::RecvError::Closed)) => {
                        Err(Status::unavailable("the coordinator chat service is no longer running"))?;
                    }
                }
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    async fn send_message(
        &self,
        mut request: Request<SendMessageRequest>,
    ) -> Result<Response<SendMessageResponse>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        let sources = image_sources(input.images).map_err(|error| *error)?;
        service
            .send_operator_message_with_image_sources(input.text, input.client_message_id.clone(), sources)
            .await
            .map_err(map::map_chat_error)?;
        let message_id = message_id_for(&service, &input.client_message_id)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(SendMessageResponse {
            client_message_id: input.client_message_id,
            message_id,
            generation_id: service.generation_id().to_owned(),
        }))
    }

    async fn upload_chat_image(
        &self,
        mut request: Request<UploadChatImageRequest>,
    ) -> Result<Response<ChatImage>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        let image = input.image.ok_or_else(|| Status::invalid_argument("missing image"))?;
        let stored = service
            .upload_chat_image(input.client_upload_id, image.data, image.filename)
            .await
            .map_err(map::map_chat_error)?;
        Ok(Response::new(prompt_chat_image(&stored)))
    }

    type GetChatImageStream = BoxStream<'static, Result<ChatImageChunk, Status>>;

    async fn get_chat_image(
        &self,
        mut request: Request<GetChatImageRequest>,
    ) -> Result<Response<Self::GetChatImageStream>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        if !is_safe_image_id(&input.image_id) {
            return Err(Status::invalid_argument("invalid image_id"));
        }
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        require_generation(&service, &input.generation_id).map_err(|error| *error)?;
        let (bytes, image) = service
            .read_chat_image(input.image_id)
            .await
            .map_err(map::map_chat_error)?;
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
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        require_generation(&service, &input.generation_id).map_err(|error| *error)?;
        service
            .answer_permission(&input.request_id, &input.option_id)
            .await
            .map_err(map::map_chat_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn cancel_turn(&self, mut request: Request<CancelTurnRequest>) -> Result<Response<Empty>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
            .await
            .map_err(|error| *error)?;
        require_generation(&service, &input.generation_id).map_err(|error| *error)?;
        service.cancel_turn().await.map_err(map::map_chat_error)?;
        Ok(Response::new(Empty {}))
    }

    async fn stop_turn(&self, mut request: Request<StopTurnRequest>) -> Result<Response<StopTurnResponse>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let service = self
            .live_for(&caller, &input.instance_id)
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
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let instance_id = resolve_instance_id(&caller, &input.instance_id).map_err(|error| *error)?;
        let snapshot = self
            .runtime()
            .map_err(|error| *error)?
            .recreate(&instance_id, &input.expected_generation_id)
            .await
            .map_err(|error| *error)?;
        Ok(Response::new(proto_instance(snapshot)))
    }

    async fn list_history(
        &self,
        mut request: Request<ListHistoryRequest>,
    ) -> Result<Response<ListHistoryResponse>, Status> {
        let caller = self.authorize(&mut request).await.map_err(|error| *error)?;
        let input = request.into_inner();
        let instance_filter = if input.instance_id.is_empty() {
            None
        } else {
            Some(resolve_instance_id(&caller, &input.instance_id).map_err(|error| *error)?)
        };
        if let CallerIdentity::RemotePairedDevice(device) = &caller
            && let Some(instance_id) = &instance_filter
            && instance_id != MAIN_COORDINATOR_INSTANCE_ID
            && instance_id != &format!("{DEVICE_PREFIX}{}", device.device_id)
        {
            return Err(Status::permission_denied(
                "this device cannot read that coordinator instance's history",
            ));
        }
        let product = input.product_id.clone();
        let before = decode_history_token(
            &input.page_token,
            instance_filter.as_deref().unwrap_or(""),
            product.as_deref().unwrap_or(""),
        )
        .map_err(|error| *error)?;
        let page = self
            .runtime()
            .map_err(|error| *error)?
            .list_history(
                instance_filter.as_deref(),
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
                instance_filter.as_deref().unwrap_or(""),
                product.as_deref().unwrap_or(""),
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
            let own = format!("{DEVICE_PREFIX}{}", device.device_id);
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
    if raw == MAIN_COORDINATOR_INSTANCE_ID {
        return Ok(raw.to_owned());
    }
    let Some(device_id) = raw.strip_prefix(DEVICE_PREFIX) else {
        return Err(Status::invalid_argument("instance_id must be main or device:<paired-device-id>").into());
    };
    if device_id.is_empty() || device_id.len() > 128 || device_id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Status::invalid_argument("invalid device instance_id").into());
    }
    Ok(raw.to_owned())
}

fn image_sources(images: Vec<ChatImageInput>) -> Result<Vec<ImageSource>, Box<Status>> {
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
                Ok(ImageSource::Stored { image_id: id })
            }
            None => Err(Status::invalid_argument("missing image.source").into()),
        })
        .collect()
}

async fn message_id_for(service: &ChatService, client_message_id: &str) -> Result<String, Box<Status>> {
    let fetch = service.fetch(0).await.map_err(map::map_chat_error)?;
    Ok(fetch
        .items
        .iter()
        .rev()
        .find_map(|item| match &item.kind {
            CoordinatorChatItemKind::Message(message)
                if message.client_message_id.as_deref() == Some(client_message_id) =>
            {
                Some(item.id.clone())
            }
            _ => None,
        })
        .unwrap_or_default())
}

async fn catch_up_frames(service: &ChatService, resume: Option<Cursor>) -> Result<Vec<ConversationFrame>, Box<Status>> {
    match resume {
        None => catch_up_snapshot(service, ResetReason::Unspecified).await,
        Some(cursor) if cursor.epoch_id == service.generation_id() => replay_frames(service, cursor.seq).await,
        Some(_) => catch_up_snapshot(service, ResetReason::EpochChanged).await,
    }
}

async fn catch_up_snapshot(
    service: &ChatService,
    reset_reason: ResetReason,
) -> Result<Vec<ConversationFrame>, Box<Status>> {
    let fetch = service.fetch(0).await.map_err(map::map_chat_error)?;
    let epoch = service.generation_id().to_owned();
    let (snapshot, watermark) = map::snapshot(*fetch, reset_reason);
    Ok(vec![
        frame(&epoch, watermark, conversation_frame::Body::Snapshot(snapshot)),
        frame(&epoch, watermark, conversation_frame::Body::CaughtUp(CaughtUp {})),
    ])
}

async fn replay_frames(service: &ChatService, after_seq: u64) -> Result<Vec<ConversationFrame>, Box<Status>> {
    let fetch = service.fetch(after_seq).await.map_err(map::map_chat_error)?;
    let epoch = service.generation_id().to_owned();
    let mut watermark = after_seq.max(fetch.last_seq);
    let mut frames = Vec::new();
    let state = fetch.state.clone();
    let in_progress = fetch.in_progress.clone();
    for item in fetch.items {
        watermark = watermark.max(item.updated_seq);
        if let Some(chat_item) = map::chat_item(item) {
            frames.push(frame(
                &epoch,
                chat_item.updated_seq,
                conversation_frame::Body::Item(chat_item),
            ));
        }
    }
    frames.push(frame(
        &epoch,
        watermark,
        conversation_frame::Body::State(map::conversation_state(&state)),
    ));
    if let Some(in_progress) = in_progress {
        watermark = watermark.max(in_progress.updated_seq);
        frames.push(frame(
            &epoch,
            in_progress.updated_seq,
            conversation_frame::Body::InProgress(map::in_progress(&in_progress)),
        ));
    }
    frames.push(frame(
        &epoch,
        watermark,
        conversation_frame::Body::CaughtUp(CaughtUp {}),
    ));
    Ok(frames)
}

fn live_frame(service: &ChatService, push: ChatPush, watermark: u64) -> Option<ConversationFrame> {
    if push.generation != service.generation_id() {
        return None;
    }
    let epoch = service.generation_id();
    match push.update {
        CoordinatorChatTopicUpdate::Item { item } => {
            if item.updated_seq <= watermark {
                return None;
            }
            let seq = item.updated_seq;
            map::chat_item(item).map(|chat_item| frame(epoch, seq, conversation_frame::Body::Item(chat_item)))
        }
        CoordinatorChatTopicUpdate::Delta { delta } => {
            if delta.seq <= watermark {
                return None;
            }
            Some(frame(
                epoch,
                delta.seq,
                conversation_frame::Body::Delta(map::delta(&delta)),
            ))
        }
        CoordinatorChatTopicUpdate::State { state } => Some(frame(
            epoch,
            watermark,
            conversation_frame::Body::State(map::conversation_state(&state)),
        )),
        CoordinatorChatTopicUpdate::Threads { .. } => None,
    }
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

fn encode_token_field(value: &str) -> String {
    value.replace('%', "%25").replace(':', "%3A")
}

fn decode_token_field(value: &str) -> String {
    value.replace("%3A", ":").replace("%25", "%")
}

pub(crate) fn encode_history_token(instance_id: &str, product_id: &str, cursor: &str) -> String {
    format!(
        "v1:{}:{}:{cursor}",
        encode_token_field(instance_id),
        encode_token_field(product_id)
    )
}

fn decode_history_token(
    token: &str,
    instance_id: &str,
    product_id: &str,
) -> Result<Option<CoordinatorHistoryCursor>, Box<Status>> {
    if token.is_empty() {
        return Ok(None);
    }
    let mut parts = token.splitn(4, ':');
    let (Some("v1"), Some(enc_instance), Some(enc_product), Some(cursor)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Status::invalid_argument("invalid history page token").into());
    };
    if decode_token_field(enc_instance) != instance_id || decode_token_field(enc_product) != product_id {
        return Err(Status::invalid_argument("page token does not match these history filters").into());
    }
    CoordinatorHistoryCursor::parse(cursor)
        .map(Some)
        .map_err(Status::invalid_argument)
        .map_err(Box::new)
}

pub(crate) async fn stop_revoked_device(runtime: &Arc<dyn CoordinatorRuntime>, device_id: &str) {
    let instance_id = format!("{DEVICE_PREFIX}{device_id}");
    if let Err(error) = runtime.stop_instance(&instance_id).await {
        tracing::warn!(device_id, %error, "revoked device coordinator teardown failed");
    }
}
