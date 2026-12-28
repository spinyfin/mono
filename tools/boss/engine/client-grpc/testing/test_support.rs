//! Shared `MockHost`-backed `CoordinatorRuntime` test double and Unix-socket
//! connector used across `boss-client-grpc` integration tests.

use boss_client_grpc::CoordinatorRuntime;
use boss_client_grpc::coordinator_service::InstanceSnapshot;
use boss_engine_coordinator_chat::{
    ChatService, ConnectionStatus, CredentialRedactor, GenerationStore, HostEndpoint, PromptImageRef, ServiceConfig,
    ServiceTuning, read_stored,
};
use boss_engine_coordinator_chat_mock_host::{MockHost, session_established_records};
use boss_protocol::{CoordinatorChatClearPoint, CoordinatorChatHistoryPage, CoordinatorChatView};
use boss_work_db::{CoordinatorHistoryCursor, WorkDb};
use hyper_util::rt::TokioIo;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tonic::Status;
use tonic::transport::{Channel, Endpoint};

struct LiveChat {
    service: ChatService,
    host: Arc<MockHost>,
}

struct InstanceHome {
    dir: tempfile::TempDir,
    live: Option<LiveChat>,
}

/// Shared in-process [`CoordinatorRuntime`] double backed by [`MockHost`] and
/// an optional [`WorkDb`] for history queries.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct TestRuntime {
    #[builder(setters(vis = ""))]
    instances: Mutex<HashMap<String, InstanceHome>>,
    stopped: Mutex<Vec<String>>,
    pub work_db: WorkDb,
    pub remote_instances: AtomicBool,
    pub send_idempotency: Arc<AtomicBool>,
    pub view_changes: tokio::sync::watch::Sender<u64>,
}

impl TestRuntime {
    pub fn new(work_db: WorkDb) -> Arc<Self> {
        Arc::new(
            Self::builder()
                .instances(Mutex::default())
                .stopped(Mutex::default())
                .work_db(work_db)
                .remote_instances(AtomicBool::new(true))
                .send_idempotency(Arc::new(AtomicBool::new(true)))
                .view_changes(tokio::sync::watch::Sender::default())
                .build(),
        )
    }

    pub async fn host(&self, instance_id: &str) -> Arc<MockHost> {
        self.instances
            .lock()
            .await
            .get(instance_id)
            .and_then(|home| home.live.as_ref())
            .map(|live| live.host.clone())
            .expect("live host")
    }

    pub async fn stopped_instances(&self) -> Vec<String> {
        self.stopped.lock().await.clone()
    }

    pub async fn snapshot(instance_id: &str, service: &ChatService) -> InstanceSnapshot {
        let state = service
            .fetch(u64::MAX)
            .await
            .map(|fetch| fetch.state)
            .unwrap_or_default();
        InstanceSnapshot {
            instance_id: instance_id.to_owned(),
            generation_id: service.generation_id().to_owned(),
            display_name: instance_id.to_owned(),
            state,
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[async_trait::async_trait]
impl CoordinatorRuntime for TestRuntime {
    fn remote_instances_enabled(&self) -> bool {
        self.remote_instances.load(Ordering::SeqCst)
    }

    fn chat_view(&self, instance_id: &str) -> CoordinatorChatView {
        self.work_db.coordinator_chat_view(instance_id).unwrap()
    }

    async fn set_chat_cleared(&self, instance_id: &str, cleared: bool) -> Result<CoordinatorChatView, Box<Status>> {
        let point = match self.live(instance_id).await? {
            Some(service) if cleared => Some(service.clear_point(now_ms()).await.unwrap()),
            None if cleared => Some(CoordinatorChatClearPoint {
                cleared_before_ms: now_ms(),
                kept: Vec::new(),
            }),
            _ => None,
        };
        let view = self
            .work_db
            .set_coordinator_chat_clear_point(instance_id, point.as_ref())
            .unwrap();
        self.view_changes.send_modify(|ticks| *ticks += 1);
        Ok(view)
    }

    fn chat_view_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.view_changes.subscribe()
    }

    fn route_remote_instance(&self, requested: &str) -> String {
        if self.remote_instances_enabled() || requested == "main" {
            requested.to_owned()
        } else {
            "main".to_owned()
        }
    }

    async fn read_generation_image(
        &self,
        instance_id: &str,
        generation_id: &str,
        image_id: &str,
    ) -> Result<(Vec<u8>, PromptImageRef), Box<Status>> {
        let root = self
            .instances
            .lock()
            .await
            .get(instance_id)
            .map(|home| home.dir.path().join("chat"))
            .ok_or_else(|| Status::not_found("coordinator instance store is not configured"))?;
        let generation_id = generation_id.to_owned();
        let image_id = image_id.to_owned();
        let stored = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let store = GenerationStore::new(root);
            let generation = store
                .open(&generation_id)
                .map_err(|_| format!("generation {generation_id} is not stored"))?;
            read_stored(&generation, &image_id).map_err(|_| "chat image is not stored in this generation".to_owned())
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?;
        stored.map_err(|reason| Box::new(Status::not_found(reason)))
    }

    async fn list_instances(&self) -> Result<Vec<InstanceSnapshot>, Box<Status>> {
        let instances = self.instances.lock().await;
        let mut snapshots = Vec::new();
        for (id, home) in instances.iter() {
            if let Some(live) = &home.live {
                snapshots.push(Self::snapshot(id, &live.service).await);
            }
        }
        Ok(snapshots)
    }

    async fn ensure_instance(&self, instance_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        let mut instances = self.instances.lock().await;
        let home = instances.entry(instance_id.to_owned()).or_insert_with(|| InstanceHome {
            dir: tempfile::tempdir().unwrap(),
            live: None,
        });
        if home.live.is_none() {
            home.live = Some(spawn_chat_in(home.dir.path(), self.send_idempotency.clone()).await);
        }
        let live = home.live.as_ref().unwrap();
        Ok(Self::snapshot(instance_id, &live.service).await)
    }

    async fn live_or_ensure(&self, instance_id: &str) -> Result<ChatService, Box<Status>> {
        self.ensure_instance(instance_id).await?;
        self.live(instance_id)
            .await?
            .ok_or_else(|| Status::failed_precondition("the chat backend is not running").into())
    }

    async fn live(&self, instance_id: &str) -> Result<Option<ChatService>, Box<Status>> {
        Ok(self
            .instances
            .lock()
            .await
            .get(instance_id)
            .and_then(|home| home.live.as_ref().map(|live| live.service.clone())))
    }

    async fn recreate(&self, instance_id: &str, expected_generation_id: &str) -> Result<InstanceSnapshot, Box<Status>> {
        let mut instances = self.instances.lock().await;
        let home = instances
            .get_mut(instance_id)
            .ok_or_else(|| Status::failed_precondition("expected_generation_id does not match the live instance"))?;
        let current = home
            .live
            .as_ref()
            .map(|live| live.service.generation_id().to_owned())
            .unwrap_or_default();
        if current != expected_generation_id {
            return Err(Status::failed_precondition("expected_generation_id does not match the live instance").into());
        }
        if let Some(live) = home.live.take() {
            live.service.shutdown().await;
        }
        home.live = Some(spawn_chat_in(home.dir.path(), self.send_idempotency.clone()).await);
        let live = home.live.as_ref().unwrap();
        Ok(Self::snapshot(instance_id, &live.service).await)
    }

    async fn stop_instance(&self, instance_id: &str) -> Result<(), Box<Status>> {
        if let Some(home) = self.instances.lock().await.get_mut(instance_id)
            && let Some(live) = home.live.take()
        {
            live.service.shutdown().await;
        }
        self.stopped.lock().await.push(instance_id.to_owned());
        Ok(())
    }

    async fn list_history(
        &self,
        instance_ids: Option<&[String]>,
        product_id: Option<&str>,
        page_size: u32,
        before: Option<&CoordinatorHistoryCursor>,
    ) -> Result<CoordinatorChatHistoryPage, Box<Status>> {
        let db = self.work_db.clone();
        let shown = instance_ids.and_then(|ids| ids.first());
        let clear = self.chat_view(shown.map_or("main", String::as_str)).point;
        let instances = instance_ids.map(|ids| ids.to_vec());
        let product = product_id.map(str::to_owned);
        let cursor = before.cloned();
        tokio::task::spawn_blocking(move || {
            db.fetch_coordinator_history_page_since(
                cursor.as_ref(),
                product.as_deref(),
                None,
                instances.as_deref(),
                clear.as_ref(),
                page_size,
            )
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
        .map_err(|error| Status::internal(error.to_string()).into())
    }
}

async fn spawn_chat_in(store_root: &Path, send_idempotency: Arc<AtomicBool>) -> LiveChat {
    std::fs::set_permissions(store_root, std::fs::Permissions::from_mode(0o700)).ok();
    let generation = GenerationStore::new(store_root.join("chat")).create().unwrap();
    let host = Arc::new(MockHost::start(
        generation.dir(),
        generation.wire_path(),
        session_established_records("sess-1"),
        true,
    ));
    let service = ChatService::start(ServiceConfig {
        generation,
        endpoint: HostEndpoint {
            socket_path: host.socket_path.clone(),
            peer_pid: std::process::id() as i32,
        },
        redactor: CredentialRedactor::none(),
        tuning: ServiceTuning {
            strict_send_idempotency: boss_engine_coordinator_chat::turns::RuntimeGate::new(move || {
                send_idempotency.load(Ordering::SeqCst)
            }),
            ..ServiceTuning::default()
        },
    })
    .await
    .unwrap();
    wait_live(&service).await;
    LiveChat { service, host }
}

/// Wait until a [`ChatService`] backed by [`MockHost`] reaches [`ConnectionStatus::Live`].
pub async fn wait_live(service: &ChatService) {
    let mut status = service.status();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(*status.borrow_and_update(), ConnectionStatus::Live) {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("chat service must reach Live");
}

/// Connect a tonic [`Channel`] to a local Unix domain socket.
pub async fn connect_unix(path: &Path) -> Channel {
    let owned = path.to_owned();
    Endpoint::from_static("http://localhost")
        .connect_with_connector(tower::service_fn(move |_| {
            let owned = owned.clone();
            async move { tokio::net::UnixStream::connect(owned).await.map(TokioIo::new) }
        }))
        .await
        .unwrap()
}
