mod pending_transport;

fn test_flags(path: std::path::PathBuf) -> FeatureFlagsStore {
    let mut flags = boss_feature_flags::REGISTRY.clone();
    flags.extend(boss_client_grpc::flags::FLAGS.iter().map(|entry| entry.spec.clone()));
    FeatureFlagsStore::with_registries(path, flags, boss_feature_flags::EXPERIMENT_REGISTRY.clone())
}
use boss_client_auth::{ClientApiConfig, ClientAuthStore};
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::limits::{ClientApiLimits, NAVIGATOR_DELTA_RING_CAPACITY};
use boss_client_grpc::session_service::now_epoch_s;
use boss_client_grpc::{
    BoardChange, BoardRuntime, BoardWriteCaller, ClientServer, ClientServerStart, EngineHealth, EngineStatus,
    NavigatorHub, NavigatorProductSnapshot, RunningServer, ScreenshotContent, ScreenshotMetadata,
    WorkItemScreenshotsList,
};
use boss_client_grpc_test_support::connect_unix;
use boss_feature_flags::{
    CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, CLIENT_MERGE_WHEN_READY_FLAG, CLIENT_NETWORK_API_FLAG,
    CLIENT_OWNER_QUESTIONS_FLAG, CLIENT_REVIEW_GUIDE_FLAG, CLIENT_WORK_ITEM_DOCUMENT_FLAG,
    CLIENT_WORK_ITEM_SCREENSHOTS_FLAG, FeatureFlagsStore,
};
use boss_protocol_client::v1::{
    board_service_client::BoardServiceClient, session_service_client::SessionServiceClient, *,
};
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, watch};
use tonic::{
    Code, Request, Status,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

struct ProductBoard {
    revision: u64,
    cards: Vec<NavigatorCard>,
}

#[derive(Default)]
struct WatchState {
    active: HashSet<String>,
    events: Vec<(String, bool)>,
}

/// Review guides and documents the board serves, and the guide opens it saw.
#[derive(Default)]
struct GuideProbeState {
    responses: HashMap<String, GetReviewGuideResponse>,
    documents: HashMap<String, String>,
    opens: Vec<(String, bool)>,
}

#[derive(Default)]
struct WriteProbeState {
    merges: Vec<(BoardWriteCaller, MergeWhenReadyRequest)>,
    answers: Vec<(BoardWriteCaller, AnswerOwnerQuestionRequest)>,
    checklist_ticks: Vec<(BoardWriteCaller, SetDescriptionChecklistItemRequest)>,
}

/// Fault injection and observation for snapshot loads, review-guide fetches, and merge requests.
#[derive(Default)]
struct LoadProbe {
    fail_next: AtomicBool,
    /// Hold to stall snapshot loads.
    hold: tokio::sync::Mutex<()>,
    counts: Mutex<HashMap<String, usize>>,
    guides: Mutex<GuideProbeState>,
    writes: Mutex<WriteProbeState>,
}

#[derive(Default)]
struct ScreenshotReaderProbe {
    reads: AtomicUsize,
    dropped: AtomicBool,
    dropped_notify: tokio::sync::Notify,
}

struct InstrumentedReader {
    data: std::io::Cursor<Vec<u8>>,
    probe: Arc<ScreenshotReaderProbe>,
}

impl std::io::Read for InstrumentedReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.probe.reads.fetch_add(1, Ordering::SeqCst);
        self.data.read(buf)
    }
}

impl Drop for InstrumentedReader {
    fn drop(&mut self) {
        self.probe.dropped.store(true, Ordering::SeqCst);
        self.probe.dropped_notify.notify_waiters();
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct TestBoardRuntime {
    boards: Mutex<HashMap<String, ProductBoard>>,
    items: Mutex<HashMap<String, WorkItem>>,
    screenshots: Mutex<HashMap<String, Vec<ScreenshotMetadata>>>,
    screenshot_bytes: Mutex<HashMap<String, Vec<u8>>>,
    screenshot_probe: Mutex<Option<Arc<ScreenshotReaderProbe>>>,
    changes: broadcast::Sender<BoardChange>,
    watches: Mutex<WatchState>,
    loading: LoadProbe,
}

impl TestBoardRuntime {
    fn new() -> Arc<Self> {
        let (changes, _) = broadcast::channel(256);
        Arc::new(Self {
            boards: Mutex::new(HashMap::new()),
            items: Mutex::new(HashMap::new()),
            screenshots: Mutex::new(HashMap::new()),
            screenshot_bytes: Mutex::new(HashMap::new()),
            screenshot_probe: Mutex::new(None),
            changes,
            watches: Mutex::new(WatchState::default()),
            loading: LoadProbe::default(),
        })
    }

    fn set_board(&self, product_id: &str, revision: u64, cards: Vec<NavigatorCard>) {
        self.boards
            .lock()
            .unwrap()
            .insert(product_id.to_owned(), ProductBoard { revision, cards });
        if self.watches.lock().unwrap().active.contains(product_id) {
            let _ = self.changes.send(BoardChange {
                product_id: product_id.to_owned(),
                revision,
            });
        }
    }

    fn load_count(&self, product_id: &str) -> usize {
        self.loading
            .counts
            .lock()
            .unwrap()
            .get(product_id)
            .copied()
            .unwrap_or(0)
    }

    fn fail_next_load(&self) {
        self.loading.fail_next.store(true, Ordering::SeqCst);
    }

    fn set_item(&self, item: WorkItem) {
        self.items.lock().unwrap().insert(item.work_item_id.clone(), item);
    }

    fn set_screenshots(&self, work_item_id: &str, screenshots: Vec<(ScreenshotMetadata, Vec<u8>)>) {
        let mut metadata = Vec::new();
        let mut bytes = self.screenshot_bytes.lock().unwrap();
        for (shot, data) in screenshots {
            bytes.insert(format!("{work_item_id}/{}", shot.screenshot_id), data);
            metadata.push(shot);
        }
        self.screenshots
            .lock()
            .unwrap()
            .insert(work_item_id.to_owned(), metadata);
    }

    fn set_guide(&self, work_item_id: &str, guide: GetReviewGuideResponse) {
        self.loading
            .guides
            .lock()
            .unwrap()
            .responses
            .insert(work_item_id.to_owned(), guide);
    }

    fn set_document(&self, work_item_id: &str, markdown: String) {
        self.loading
            .guides
            .lock()
            .unwrap()
            .documents
            .insert(work_item_id.to_owned(), markdown);
    }

    fn opens(&self) -> Vec<(String, bool)> {
        self.loading.guides.lock().unwrap().opens.clone()
    }

    fn merges(&self) -> Vec<(BoardWriteCaller, MergeWhenReadyRequest)> {
        self.loading.writes.lock().unwrap().merges.clone()
    }

    fn answers(&self) -> Vec<(BoardWriteCaller, AnswerOwnerQuestionRequest)> {
        self.loading.writes.lock().unwrap().answers.clone()
    }

    fn checklist_ticks(&self) -> Vec<(BoardWriteCaller, SetDescriptionChecklistItemRequest)> {
        self.loading.writes.lock().unwrap().checklist_ticks.clone()
    }

    fn watched_events(&self) -> Vec<(String, bool)> {
        self.watches.lock().unwrap().events.clone()
    }
}

#[async_trait::async_trait]
impl BoardRuntime for TestBoardRuntime {
    async fn list_pending_work(&self, _product_id: &str) -> Result<ListPendingWorkResponse, Box<Status>> {
        Ok(ListPendingWorkResponse::default())
    }
    async fn start_work_item(
        &self,
        _caller: BoardWriteCaller,
        _id: &str,
    ) -> Result<StartWorkItemResponse, Box<Status>> {
        Ok(StartWorkItemResponse {
            outcome: StartWorkOutcome::Queued.into(),
            reason: "All workers are busy.".into(),
            execution_id: Some("execution".into()),
        })
    }

    async fn load_navigator_snapshot(&self, product_id: &str) -> Result<NavigatorProductSnapshot, Box<Status>> {
        *self
            .loading
            .counts
            .lock()
            .unwrap()
            .entry(product_id.to_owned())
            .or_default() += 1;
        let _hold = self.loading.hold.lock().await;
        if self.loading.fail_next.swap(false, Ordering::SeqCst) {
            return Err(Status::unavailable("transient load failure").into());
        }
        let boards = self.boards.lock().unwrap();
        let board = boards
            .get(product_id)
            .ok_or_else(|| Status::not_found(format!("unknown product: {product_id}")))?;
        Ok(NavigatorProductSnapshot {
            revision: board.revision,
            cards: board.cards.clone(),
        })
    }

    async fn get_work_item(&self, work_item_id: &str) -> Result<WorkItem, Box<Status>> {
        self.items
            .lock()
            .unwrap()
            .get(work_item_id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("unknown work item: {work_item_id}")).into())
    }

    async fn get_review_guide(&self, work_item_id: &str, on_open: bool) -> Result<GetReviewGuideResponse, Box<Status>> {
        let mut guides = self.loading.guides.lock().unwrap();
        guides.opens.push((work_item_id.to_owned(), on_open));
        guides
            .responses
            .get(work_item_id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("unknown review guide: {work_item_id}")).into())
    }

    async fn list_work_item_screenshots(&self, work_item_id: &str) -> Result<WorkItemScreenshotsList, Box<Status>> {
        let screenshots = self
            .screenshots
            .lock()
            .unwrap()
            .get(work_item_id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("unknown work item: {work_item_id}")))?;
        let current_revision_seq = screenshots
            .iter()
            .filter_map(|shot| shot.revision_seq)
            .max()
            .or(Some(0));
        Ok(WorkItemScreenshotsList {
            root_id: work_item_id.to_owned(),
            current_revision_seq,
            screenshots,
        })
    }

    async fn get_work_item_screenshot(
        &self,
        work_item_id: &str,
        screenshot_id: &str,
    ) -> Result<ScreenshotContent, Box<Status>> {
        let screenshot = self
            .screenshots
            .lock()
            .unwrap()
            .get(work_item_id)
            .and_then(|shots| shots.iter().find(|shot| shot.screenshot_id == screenshot_id))
            .cloned()
            .ok_or_else(|| Status::not_found("screenshot not found for this work item"))?;
        let bytes = self
            .screenshot_bytes
            .lock()
            .unwrap()
            .get(&format!("{work_item_id}/{screenshot_id}"))
            .cloned()
            .ok_or_else(|| Status::not_found("screenshot bytes are missing"))?;
        let reader: Box<dyn std::io::Read + Send> = if let Some(probe) = self.screenshot_probe.lock().unwrap().take() {
            Box::new(InstrumentedReader {
                data: std::io::Cursor::new(bytes),
                probe,
            })
        } else {
            Box::new(std::io::Cursor::new(bytes))
        };
        Ok(ScreenshotContent { screenshot, reader })
    }

    async fn get_work_item_document(&self, work_item_id: &str) -> Result<String, Box<Status>> {
        self.loading
            .guides
            .lock()
            .unwrap()
            .documents
            .get(work_item_id)
            .cloned()
            .ok_or_else(|| boss_client_grpc::document::no_document(work_item_id))
    }

    async fn merge_when_ready(
        &self,
        caller: BoardWriteCaller,
        request: MergeWhenReadyRequest,
    ) -> Result<MergeWhenReadyResponse, Box<Status>> {
        self.loading
            .writes
            .lock()
            .unwrap()
            .merges
            .push((caller, request.clone()));
        if !self.items.lock().unwrap().contains_key(&request.work_item_id) {
            return Err(Status::not_found(format!("unknown work item: {}", request.work_item_id)).into());
        }
        Ok(MergeWhenReadyResponse {
            root_id: request.work_item_id,
            client_request_id: request.client_request_id,
            outcome: MergeOutcome::Accepted.into(),
            refusal_reason: MergeRefusalReason::Unspecified.into(),
            detail: "Merge requested.".into(),
        })
    }

    async fn answer_owner_question(
        &self,
        caller: BoardWriteCaller,
        request: AnswerOwnerQuestionRequest,
    ) -> Result<AnswerOwnerQuestionResponse, Box<Status>> {
        self.loading
            .writes
            .lock()
            .unwrap()
            .answers
            .push((caller, request.clone()));
        Ok(AnswerOwnerQuestionResponse {
            question_id: request.question_id,
            outcome: OwnerQuestionAnswerOutcome::Accepted.into(),
            recorded_answer: request.answer,
            detail: String::new(),
        })
    }

    async fn set_description_checklist_item(
        &self,
        caller: BoardWriteCaller,
        request: SetDescriptionChecklistItemRequest,
    ) -> Result<WorkItem, Box<Status>> {
        self.loading
            .writes
            .lock()
            .unwrap()
            .checklist_ticks
            .push((caller, request.clone()));
        self.items
            .lock()
            .unwrap()
            .get(&request.work_item_id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("unknown work item: {}", request.work_item_id)).into())
    }

    fn subscribe_board_changes(&self) -> broadcast::Receiver<BoardChange> {
        self.changes.subscribe()
    }

    fn set_product_watched(&self, product_id: &str, active: bool) {
        let mut watches = self.watches.lock().unwrap();
        if active {
            watches.active.insert(product_id.to_owned());
        } else {
            watches.active.remove(product_id);
        }
        watches.events.push((product_id.to_owned(), active));
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _directory: tempfile::TempDir,
    runtime: Arc<TestBoardRuntime>,
    store: ClientAuthStore,
    flags: Arc<FeatureFlagsStore>,
    _server: RunningServer,
    board: BoardServiceClient<Channel>,
    remote_board: BoardServiceClient<Channel>,
    remote_session: SessionServiceClient<Channel>,
}

impl Fixture {
    async fn start(ring_capacity: Option<usize>) -> Self {
        let (directory, db) = boss_work_db::test_support::open_db();
        let store = ClientAuthStore::open(db).unwrap();
        let flags = Arc::new(test_flags(directory.path().join("flags.toml")));
        let (_status, receiver) = watch::channel(EngineStatus {
            health: EngineHealth::Healthy as i32,
            engine_version: "test-engine".into(),
            ..Default::default()
        });
        let runtime = TestBoardRuntime::new();
        let tls = directory.path().join("tls");
        let server = ClientServer::start_with_coordinator(
            ClientServerStart::builder()
                .path(directory.path().join("engine.grpc.sock"))
                .config(
                    ClientApiConfig::builder()
                        .listen("127.0.0.1:0")
                        .tls_dir(tls.clone())
                        .build(),
                )
                .fixture(true)
                .auth(store.clone())
                .flags(flags.clone())
                .classify(Arc::new(|_| LocalPeerClass::Operator))
                .status(receiver)
                .board(runtime.clone())
                .maybe_navigator_ring_capacity(ring_capacity)
                .build(),
        )
        .await
        .unwrap();
        let local = connect_unix(&server.local_path).await;
        let ca = std::fs::read(tls.join("ca.pem")).unwrap();
        let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
            .unwrap()
            .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
            .unwrap()
            .connect()
            .await
            .unwrap();
        Self {
            _directory: directory,
            runtime,
            store,
            flags,
            _server: server,
            board: BoardServiceClient::new(local),
            remote_board: BoardServiceClient::new(remote.clone()),
            remote_session: SessionServiceClient::new(remote),
        }
    }

    async fn pair(&mut self) -> RedeemPairingTokenResponse {
        let invite = self.store.create_invite("Phone", now_epoch_s()).unwrap();
        self.remote_session
            .redeem_pairing_token(RedeemPairingTokenRequest {
                pairing_token: invite.secret.encode(),
                device_name: "Phone".into(),
                client_platform: "ios".into(),
                client_version: "1".into(),
            })
            .await
            .unwrap()
            .into_inner()
    }
}

fn request<T>(value: T, token: Option<&str>) -> Request<T> {
    let mut request = Request::new(value);
    request.metadata_mut().insert("x-boss-wire-epoch", "1".parse().unwrap());
    if let Some(token) = token {
        request
            .metadata_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    request
}

fn card(root_id: &str, section: NavigatorSection, sort_key: &str, title: &str) -> NavigatorCard {
    NavigatorCard {
        root_id: root_id.into(),
        product_id: "prod-1".into(),
        title: title.into(),
        section: section as i32,
        sort_key: sort_key.into(),
        reason_label: match section {
            NavigatorSection::Ready => "Ready to merge".into(),
            NavigatorSection::Working => "Implementing".into(),
            NavigatorSection::NeedsAttention => "Question".into(),
            NavigatorSection::Unspecified => String::new(),
        },
        activities: vec![],
        pr_url: (section == NavigatorSection::Ready)
            .then(|| format!("https://github.com/spinyfin/mono/pull/{root_id}")),
        ci_status: "passing".into(),
        merge_readiness: "ready".into(),
        merge_readiness_tone: "good".into(),
        short_id: Some(7),
        merge: None,
        owner_questions: vec![],
        human_driven: false,
        human_task_sort_key: None,
    }
}

async fn assemble_review_guide_stream(stream: &mut tonic::Streaming<ReviewGuideChunk>) -> GetReviewGuideResponse {
    let mut header = None;
    let mut bytes = Vec::new();
    let mut byte_len = None;
    let mut chunks = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.expect("review guide stream returned error");
        if let Some(next_header) = chunk.header {
            header = Some(next_header);
            byte_len = Some(chunk.markdown_byte_len);
        }
        assert_eq!(chunk.offset, bytes.len() as u64);
        bytes.extend_from_slice(&chunk.markdown);
        chunks += 1;
        if chunk.eof {
            break;
        }
    }
    assert!(chunks > 1, "an oversize guide must arrive in more than one chunk");
    assert_eq!(byte_len, Some(bytes.len() as u64));
    let mut response = header.expect("header on first chunk");
    if let Some(guide) = response.guide.as_mut() {
        guide.markdown = String::from_utf8(bytes).expect("utf-8 markdown");
    } else {
        assert!(bytes.is_empty());
    }
    response
}

async fn next_frame(stream: &mut tonic::Streaming<NavigatorFrame>) -> NavigatorFrame {
    tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("timed out waiting for navigator frame")
        .expect("navigator stream ended unexpectedly")
        .expect("navigator stream returned error")
}

#[test]
fn default_navigator_hub_uses_calibrated_n_ring_capacity() {
    let runtime = TestBoardRuntime::new();
    let hub = NavigatorHub::new(runtime);
    assert_eq!(hub.ring_capacity(), NAVIGATOR_DELTA_RING_CAPACITY);
    assert_eq!(
        hub.ring_capacity(),
        ClientApiLimits::CALIBRATED.navigator_delta_ring_capacity
    );
}

#[tokio::test]
async fn watch_navigator_validates_requests_and_projects_only_v1_sections() {
    let mut fixture = Fixture::start(None).await;
    fixture.runtime.set_board(
        "prod-1",
        10,
        vec![
            card("w-b", NavigatorSection::Working, "1-b", "Working B"),
            card("r-1", NavigatorSection::Ready, "0-a", "Ready A"),
            card("w-a", NavigatorSection::Working, "1-a", "Working A"),
            card("other", NavigatorSection::Unspecified, "2-x", "Ignored"),
        ],
    );

    let err = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: String::new(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);

    let err = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![NavigatorSection::Unspecified as i32],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);

    let mut stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();

    let snapshot_frame = next_frame(&mut stream).await;
    let cursor = snapshot_frame.cursor.unwrap();
    assert_eq!(cursor.seq, 1);
    let Some(navigator_frame::Body::Snapshot(snapshot)) = snapshot_frame.body else {
        panic!("expected snapshot frame");
    };
    assert_eq!(snapshot.reset_reason, ResetReason::Unspecified as i32);
    let ids: Vec<&str> = snapshot.cards.iter().map(|c| c.root_id.as_str()).collect();
    assert_eq!(ids, ["r-1", "w-a", "w-b"]);

    let caught_up = next_frame(&mut stream).await;
    assert!(matches!(caught_up.body, Some(navigator_frame::Body::CaughtUp(_))));
    assert_eq!(caught_up.cursor.unwrap(), cursor);

    drop(stream);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let events = fixture.runtime.watched_events();
            if events.contains(&("prod-1".to_owned(), true)) && events.contains(&("prod-1".to_owned(), false)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watcher guard should notify runtime on subscribe and drop");
}

#[tokio::test]
async fn multi_client_streaming_filters_sections_and_transitions_cards() {
    let mut fixture = Fixture::start(None).await;
    fixture.runtime.set_board(
        "prod-1",
        10,
        vec![card("item-1", NavigatorSection::Working, "1-a", "Initial")],
    );

    let mut all_stream = fixture
        .board
        .clone()
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut ready_stream = fixture
        .board
        .clone()
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![NavigatorSection::Ready as i32],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut working_stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![NavigatorSection::Working as i32],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();

    // Drain initial Snapshot + CaughtUp on all 3 streams.
    for stream in [&mut all_stream, &mut ready_stream, &mut working_stream] {
        let _ = next_frame(stream).await;
        let _ = next_frame(stream).await;
    }

    // Move item-1 from Working -> Ready at a non-contiguous global revision (15).
    fixture.runtime.set_board(
        "prod-1",
        15,
        vec![card("item-1", NavigatorSection::Ready, "0-a", "PR ready")],
    );

    let all_delta = next_frame(&mut all_stream).await;
    assert_eq!(all_delta.cursor.unwrap().seq, 2);
    let Some(navigator_frame::Body::Delta(all_body)) = all_delta.body else {
        panic!("expected delta for all_stream");
    };
    assert_eq!(all_body.base_seq, 1);
    assert_eq!(all_body.upserted_cards.len(), 1);
    assert_eq!(all_body.upserted_cards[0].section, NavigatorSection::Ready as i32);
    assert!(all_body.removed_root_ids.is_empty());

    let ready_delta = next_frame(&mut ready_stream).await;
    let Some(navigator_frame::Body::Delta(ready_body)) = ready_delta.body else {
        panic!("expected delta for ready_stream");
    };
    assert_eq!(ready_body.base_seq, 1);
    assert_eq!(
        ready_body
            .upserted_cards
            .iter()
            .map(|c| c.root_id.as_str())
            .collect::<Vec<_>>(),
        ["item-1"]
    );
    assert!(ready_body.removed_root_ids.is_empty());

    let working_delta = next_frame(&mut working_stream).await;
    let Some(navigator_frame::Body::Delta(working_body)) = working_delta.body else {
        panic!("expected delta for working_stream");
    };
    assert_eq!(working_body.base_seq, 1);
    assert!(working_body.upserted_cards.is_empty());
    assert_eq!(working_body.removed_root_ids, ["item-1"]);

    // Remove item-1 completely at revision 22.
    fixture.runtime.set_board("prod-1", 22, vec![]);
    let working_delta2 = next_frame(&mut working_stream).await;
    assert_eq!(working_delta2.cursor.unwrap().seq, 3);
    let Some(navigator_frame::Body::Delta(body2)) = working_delta2.body else {
        panic!("expected delta advancing working_stream cursor");
    };
    assert_eq!(body2.base_seq, 2);
    assert_eq!(body2.removed_root_ids, ["item-1"]);
}

#[tokio::test]
async fn reconnect_serves_deltas_within_n_ring_and_snapshots_on_expiry_or_epoch_change() {
    let mut fixture = Fixture::start(Some(4)).await;
    fixture.runtime.set_board(
        "prod-1",
        1,
        vec![card("card-1", NavigatorSection::Working, "1-a", "v1")],
    );

    // Cold connect records the initial (epoch, seq=1) cursor.
    let mut stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let initial = next_frame(&mut stream).await;
    let _ = next_frame(&mut stream).await;
    let start_cursor = initial.cursor.unwrap();
    assert_eq!(start_cursor.seq, 1);

    // Keep one live watcher open so each revision is pushed into the ring.
    let mut keeper = fixture
        .board
        .clone()
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: Some(start_cursor.clone()),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    // Resuming at exact head emits immediate CaughtUp with zero snapshot/delta.
    let head_caught_up = next_frame(&mut keeper).await;
    assert!(matches!(head_caught_up.body, Some(navigator_frame::Body::CaughtUp(_))));
    drop(stream);

    // Push 4 revisions (exact N_ring = 4 boundary) and wait for keeper to observe rev 5.
    for rev in 2..=5u64 {
        fixture.runtime.set_board(
            "prod-1",
            rev,
            vec![card("card-1", NavigatorSection::Working, "1-a", &format!("v{rev}"))],
        );
        let frame = next_frame(&mut keeper).await;
        assert_eq!(frame.cursor.unwrap().seq, rev);
    }

    // Reconnect from start_cursor (seq=1): still within N_ring=4, so deltas only!
    let mut catch_up = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: Some(start_cursor.clone()),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let mut expected_base = 1u64;
    for rev in 2..=5u64 {
        let frame = next_frame(&mut catch_up).await;
        let cursor = frame.cursor.unwrap();
        assert_eq!(cursor.epoch_id, start_cursor.epoch_id);
        assert_eq!(cursor.seq, rev);
        let Some(navigator_frame::Body::Delta(delta)) = frame.body else {
            panic!("expected delta frame at rev {rev}");
        };
        assert_eq!(delta.base_seq, expected_base);
        assert_eq!(delta.upserted_cards[0].title, format!("v{rev}"));
        expected_base = rev;
    }
    let caught_up = next_frame(&mut catch_up).await;
    assert!(matches!(caught_up.body, Some(navigator_frame::Body::CaughtUp(_))));
    drop(catch_up);

    // Push one more revision (rev=6): now 5 deltas since seq=1, exceeding N_ring=4.
    fixture.runtime.set_board(
        "prod-1",
        6,
        vec![card("card-1", NavigatorSection::Working, "1-a", "v6")],
    );
    let _ = next_frame(&mut keeper).await;

    // Reconnect from start_cursor (seq=1): must transparently reset with CURSOR_EXPIRED.
    let mut expired = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: Some(start_cursor.clone()),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let snap_frame = next_frame(&mut expired).await;
    assert_eq!(snap_frame.cursor.as_ref().unwrap().seq, 6);
    let Some(navigator_frame::Body::Snapshot(snapshot)) = snap_frame.body else {
        panic!("expected CURSOR_EXPIRED snapshot");
    };
    assert_eq!(snapshot.reset_reason, ResetReason::CursorExpired as i32);
    assert_eq!(snapshot.cards[0].title, "v6");
    let _ = next_frame(&mut expired).await;
    drop(expired);

    // Reconnect with a foreign epoch (simulating engine restart): EPOCH_CHANGED.
    let mut restarted = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: Some(Cursor {
                    epoch_id: "previous-engine-epoch".into(),
                    seq: 6,
                }),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let restart_snap = next_frame(&mut restarted).await;
    let Some(navigator_frame::Body::Snapshot(snapshot)) = restart_snap.body else {
        panic!("expected EPOCH_CHANGED snapshot");
    };
    assert_eq!(snapshot.reset_reason, ResetReason::EpochChanged as i32);
    let _ = next_frame(&mut restarted).await;
    drop(restarted);

    // Trigger an engine revision regression (6 -> 2): live subscriber
    // receives an automatic SNAPSHOT with a brand new epoch_id.
    fixture.runtime.set_board(
        "prod-1",
        2,
        vec![card("card-1", NavigatorSection::Ready, "0-a", "after-gap")],
    );
    let gap_snap = next_frame(&mut keeper).await;
    let new_cursor = gap_snap.cursor.unwrap();
    assert_ne!(new_cursor.epoch_id, start_cursor.epoch_id);
    assert_eq!(new_cursor.seq, 1);
    let Some(navigator_frame::Body::Snapshot(snapshot)) = gap_snap.body else {
        panic!("expected EPOCH_CHANGED snapshot on revision gap");
    };
    assert_eq!(snapshot.reset_reason, ResetReason::EpochChanged as i32);
    assert_eq!(snapshot.cards[0].title, "after-gap");
    let gap_caught_up = next_frame(&mut keeper).await;
    assert!(matches!(gap_caught_up.body, Some(navigator_frame::Body::CaughtUp(_))));
}

#[tokio::test]
async fn screenshot_rpcs_stream_in_chunks_and_enforce_family_auth_and_flag() {
    let mut fixture = Fixture::start(None).await;
    let byte_len = boss_protocol::ATTACHMENT_MAX_BYTES as usize;
    let metadata = ScreenshotMetadata {
        screenshot_id: "atc_1".into(),
        execution_id: "exec-1".into(),
        work_item_id: "task-1".into(),
        caption: "Before the change".into(),
        media_type: "png".into(),
        pixel_width: 900,
        pixel_height: 1600,
        byte_len: byte_len as u64,
        source_name: "before.png".into(),
        created_at: "1767225600".into(),
        reclaimed_at: None,
        revision_seq: None,
    };
    let bytes = vec![7u8; byte_len];
    fixture
        .runtime
        .set_screenshots("task-1", vec![(metadata, bytes.clone())]);

    // No pairing credential is refused on both list and fetch.
    let unauthenticated = fixture
        .remote_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(unauthenticated.code(), Code::Unauthenticated);
    let unauthenticated_fetch = fixture
        .remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_1".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(unauthenticated_fetch.code(), Code::Unauthenticated);

    let paired = fixture.pair().await;
    let listed = fixture
        .remote_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.root_id, "task-1");
    assert_eq!(listed.current_revision_seq, Some(0));
    assert_eq!(listed.screenshots.len(), 1);
    assert_eq!(listed.screenshots[0].caption, "Before the change");
    assert_eq!(listed.screenshots[0].byte_len, bytes.len() as u64);

    // A different work item cannot fetch the row.
    let wrong_family = fixture
        .remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-2".into(),
                screenshot_id: "atc_1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(wrong_family.code(), Code::NotFound);

    let mut stream = fixture
        .remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let mut assembled = Vec::new();
    let mut chunks = 0usize;
    let mut saw_metadata = false;
    while let Some(chunk) = stream.message().await.unwrap() {
        assert_eq!(chunk.offset, assembled.len() as u64);
        if chunks == 0 {
            let metadata = chunk.screenshot.expect("metadata on first chunk");
            assert_eq!(metadata.screenshot_id, "atc_1");
            assert_eq!(metadata.execution_id, "exec-1");
            assert_eq!(metadata.source_name, "before.png");
            saw_metadata = true;
        } else {
            assert!(chunk.screenshot.is_none());
        }
        assembled.extend_from_slice(&chunk.data);
        chunks += 1;
        if chunk.eof {
            break;
        }
    }
    assert!(saw_metadata);
    assert!(chunks >= 128, "64 KiB chunks must stream the largest image");
    assert_eq!(assembled, bytes);

    // Revocation cuts off both calls.
    fixture.store.revoke_device(&paired.device_id, now_epoch_s()).unwrap();
    let revoked = fixture
        .remote_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(revoked.code(), Code::Unauthenticated);
    let revoked_fetch = fixture
        .remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(revoked_fetch.code(), Code::Unauthenticated);

    // The kill switch removes the capability and refuses both calls.
    let second = fixture.pair().await;
    fixture.flags.set(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG, false).unwrap();
    let disabled = fixture
        .remote_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            Some(&second.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(disabled.code(), Code::FailedPrecondition);
    let disabled_fetch = fixture
        .remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_1".into(),
            },
            Some(&second.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(disabled_fetch.code(), Code::FailedPrecondition);
    let handshake = fixture
        .remote_session
        .handshake(request(
            HandshakeRequest {
                min_wire_epoch: 1,
                max_wire_epoch: 1,
                client_platform: "ios".into(),
                client_version: "1".into(),
                client_capabilities: vec![],
            },
            Some(&second.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let Some(handshake_response::Outcome::Accepted(accepted)) = handshake.outcome else {
        panic!("handshake must be accepted");
    };
    assert!(
        !accepted
            .server_capabilities
            .iter()
            .any(|capability| capability == "work-item-screenshots/1")
    );
}

#[tokio::test]
async fn get_work_item_and_remote_auth_enforcement() {
    let mut fixture = Fixture::start(None).await;
    let item_card = card("task-1", NavigatorSection::Ready, "0-a", "Ship board service");
    fixture.runtime.set_board("prod-1", 1, vec![item_card.clone()]);
    fixture.runtime.set_item(WorkItem {
        work_item_id: "task-1".into(),
        root_id: "task-1".into(),
        product_id: "prod-1".into(),
        title: "Ship board service".into(),
        description_markdown: "# Details".into(),
        status: "in_review".into(),
        card: Some(item_card),
        short_id: Some(7),
        review_guide: None,
        screenshots_available: false,
        owner_questions: vec![],
        document: None,
        review_guide_absence_reason: None,
    });

    let item = fixture
        .board
        .get_work_item(request(
            GetWorkItemRequest {
                work_item_id: "task-1".into(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(item.title, "Ship board service");
    assert_eq!(item.description_markdown, "# Details");

    let missing = fixture
        .board
        .get_work_item(request(
            GetWorkItemRequest {
                work_item_id: "nope".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);

    // Remote paired device streams over TLS and terminates on revocation.
    let paired = fixture.pair().await;
    let mut remote_stream = fixture
        .remote_board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut remote_stream).await;
    let _ = next_frame(&mut remote_stream).await;

    fixture.store.revoke_device(&paired.device_id, now_epoch_s()).unwrap();
    let terminated = tokio::time::timeout(Duration::from_secs(5), remote_stream.next())
        .await
        .expect("revoked remote stream should close promptly")
        .expect("expected terminal status")
        .unwrap_err();
    assert_eq!(terminated.code(), Code::Unauthenticated);

    // Disabling client_network_api terminates a second device's active stream.
    let paired2 = fixture.pair().await;
    let mut remote_stream2 = fixture
        .remote_board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            Some(&paired2.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut remote_stream2).await;
    let _ = next_frame(&mut remote_stream2).await;

    fixture.flags.set(CLIENT_NETWORK_API_FLAG, false).unwrap();
    let disabled = tokio::time::timeout(Duration::from_secs(5), remote_stream2.next())
        .await
        .expect("stream should close when client_network_api turns off")
        .expect("expected terminal status")
        .unwrap_err();
    assert_eq!(disabled.code(), Code::Unavailable);
}

#[tokio::test]
async fn same_revision_change_advances_sequence_without_epoch_reset() {
    let mut fixture = Fixture::start(Some(4)).await;
    fixture.runtime.set_board(
        "prod-1",
        10,
        vec![card("card-1", NavigatorSection::Working, "1-a", "v1")],
    );

    let mut stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let snap = next_frame(&mut stream).await;
    let initial_cursor = snap.cursor.unwrap();
    assert_eq!(initial_cursor.seq, 1);
    let _ = next_frame(&mut stream).await;

    // Mutate card content at the exact same engine revision (10).
    fixture.runtime.set_board(
        "prod-1",
        10,
        vec![card("card-1", NavigatorSection::Working, "1-a", "v2-same-rev")],
    );
    let delta = next_frame(&mut stream).await;
    let delta_cursor = delta.cursor.unwrap();
    assert_eq!(delta_cursor.epoch_id, initial_cursor.epoch_id);
    assert_eq!(delta_cursor.seq, 2);
    let Some(navigator_frame::Body::Delta(body)) = delta.body else {
        panic!("expected delta frame for same-revision projection change, not snapshot reset");
    };
    assert_eq!(body.base_seq, 1);
    assert_eq!(body.upserted_cards[0].title, "v2-same-rev");

    // Reconnecting from the initial cursor replays the delta inside the same epoch.
    let mut replay = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: Some(initial_cursor.clone()),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let replayed = next_frame(&mut replay).await;
    assert_eq!(replayed.cursor.unwrap().epoch_id, initial_cursor.epoch_id);
    assert!(matches!(replayed.body, Some(navigator_frame::Body::Delta(_))));
    let caught_up = next_frame(&mut replay).await;
    assert!(matches!(caught_up.body, Some(navigator_frame::Body::CaughtUp(_))));
}

#[tokio::test]
async fn transient_refresh_failure_retries_and_delivers_delta() {
    let mut fixture = Fixture::start(None).await;
    fixture.runtime.set_board(
        "prod-1",
        1,
        vec![card("card-1", NavigatorSection::Working, "1-a", "v1")],
    );

    let mut stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let _ = next_frame(&mut stream).await;
    let _ = next_frame(&mut stream).await;

    fixture.runtime.fail_next_load();
    fixture.runtime.set_board(
        "prod-1",
        2,
        vec![card("card-1", NavigatorSection::Ready, "0-a", "recovered")],
    );

    let delta = next_frame(&mut stream).await;
    assert_eq!(delta.cursor.unwrap().seq, 2);
    let Some(navigator_frame::Body::Delta(body)) = delta.body else {
        panic!("expected recovered delta frame after retry");
    };
    assert_eq!(body.upserted_cards[0].title, "recovered");
}

#[tokio::test]
async fn burst_of_board_changes_is_coalesced_into_one_reload_per_product() {
    let mut fixture = Fixture::start(None).await;
    let mut streams = Vec::new();
    for product_id in ["prod-1", "prod-2"] {
        fixture.runtime.set_board(
            product_id,
            1,
            vec![card("card-1", NavigatorSection::Working, "1-a", "v1")],
        );
        let mut stream = fixture
            .board
            .watch_navigator(request(
                WatchNavigatorRequest {
                    product_id: product_id.into(),
                    sections: vec![],
                    resume_cursor: None,
                },
                None,
            ))
            .await
            .unwrap()
            .into_inner();
        let _ = next_frame(&mut stream).await;
        let _ = next_frame(&mut stream).await;
        streams.push(stream);
    }
    let baseline = fixture.runtime.load_count("prod-1");

    // Stall the listener inside its first reload, then queue a burst behind it.
    let hold = fixture.runtime.loading.hold.lock().await;
    let update = |product_id: &str, revision: u64| {
        let title = format!("v{revision}");
        fixture.runtime.set_board(
            product_id,
            revision,
            vec![card("card-1", NavigatorSection::Working, "1-a", &title)],
        );
    };
    update("prod-1", 2);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.runtime.load_count("prod-1") == baseline {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("listener must start reloading");
    for revision in 3..=52 {
        update("prod-1", revision);
    }
    // Queued last: once it is delivered, the whole burst has been processed.
    update("prod-2", 2);
    drop(hold);

    let _ = next_frame(&mut streams[1]).await;
    assert_eq!(fixture.runtime.load_count("prod-1") - baseline, 2);
}

#[tokio::test]
async fn get_review_guide_records_on_open_once_and_rejects_unauthorised() {
    let mut fixture = Fixture::start(None).await;
    fixture.runtime.set_guide(
        "task-1",
        GetReviewGuideResponse {
            state: ReviewGuideState::Ready.into(),
            guide: Some(ReviewGuide {
                version_id: "ver-1".into(),
                markdown: "# Guide".into(),
                generated_at: "2026-12-26T00:00:00Z".into(),
                current: true,
            }),
            findings: None,
            error: None,
        },
    );

    let opened = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(opened.guide.as_ref().unwrap().version_id, "ver-1");
    assert!(opened.guide.as_ref().unwrap().current);

    let retried = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: false,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retried.guide.as_ref().unwrap().version_id, "ver-1");
    assert_eq!(
        fixture.runtime.opens(),
        vec![("task-1".into(), true), ("task-1".into(), false)]
    );

    let missing = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "nope".into(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);

    let remote = fixture
        .remote_board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(remote.code(), Code::Unauthenticated);
}

#[tokio::test]
async fn get_review_guide_is_unimplemented_when_the_kill_switch_is_off() {
    let mut fixture = Fixture::start(None).await;
    fixture.flags.set(CLIENT_REVIEW_GUIDE_FLAG, false).unwrap();
    let err = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unimplemented);
    assert!(fixture.runtime.opens().is_empty());
}

#[tokio::test]
async fn get_review_guide_rejects_an_empty_work_item_id() {
    let mut fixture = Fixture::start(None).await;
    let err = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: String::new(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(fixture.runtime.opens().is_empty());
}

#[tokio::test]
async fn get_review_guide_delivers_a_guide_at_the_markdown_bound() {
    use boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES;
    let mut fixture = Fixture::start(None).await;
    let markdown = "a".repeat(MAX_REVIEW_GUIDE_MARKDOWN_BYTES);
    fixture.runtime.set_guide(
        "task-1",
        GetReviewGuideResponse {
            state: ReviewGuideState::Ready.into(),
            guide: Some(ReviewGuide {
                version_id: "ver-bound".into(),
                markdown: markdown.clone(),
                generated_at: "2026-12-26T00:00:00Z".into(),
                current: true,
            }),
            findings: None,
            error: None,
        },
    );
    let opened = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: false,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(opened.guide.as_ref().unwrap().markdown, markdown);
}

#[tokio::test]
async fn get_review_guide_refuses_markdown_above_the_unary_bound() {
    use boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES;
    let mut fixture = Fixture::start(None).await;
    let markdown = "c".repeat(MAX_REVIEW_GUIDE_MARKDOWN_BYTES + 1);
    fixture.runtime.set_guide(
        "task-1",
        GetReviewGuideResponse {
            state: ReviewGuideState::Ready.into(),
            guide: Some(ReviewGuide {
                version_id: "ver-oversize".into(),
                markdown,
                generated_at: "2026-12-26T00:00:00Z".into(),
                current: true,
            }),
            findings: None,
            error: None,
        },
    );
    let err = fixture
        .board
        .get_review_guide(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: false,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert!(err.message().contains("unary limit"));
}

#[tokio::test]
async fn get_review_guide_stream_delivers_a_guide_above_the_unary_bound_whole() {
    use boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES;
    let mut fixture = Fixture::start(None).await;
    let markdown = "c".repeat(MAX_REVIEW_GUIDE_MARKDOWN_BYTES + 1);
    fixture.runtime.set_guide(
        "task-1",
        GetReviewGuideResponse {
            state: ReviewGuideState::Ready.into(),
            guide: Some(ReviewGuide {
                version_id: "ver-oversize".into(),
                markdown: markdown.clone(),
                generated_at: "2026-12-26T00:00:00Z".into(),
                current: true,
            }),
            findings: Some(ReviewGuideFindings {
                status_text: "No open findings".into(),
                addendum_markdown: "- none".into(),
            }),
            error: None,
        },
    );
    let mut stream = fixture
        .board
        .get_review_guide_stream(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let opened = assemble_review_guide_stream(&mut stream).await;
    let guide = opened.guide.expect("guide");
    assert_eq!(guide.version_id, "ver-oversize");
    assert_eq!(guide.markdown, markdown);
    assert!(guide.current);
    assert_eq!(
        opened.findings.as_ref().map(|findings| findings.status_text.as_str()),
        Some("No open findings")
    );
    assert_eq!(fixture.runtime.opens(), vec![("task-1".into(), true)]);
}

#[tokio::test]
async fn get_review_guide_stream_is_unimplemented_when_the_kill_switch_is_off() {
    let mut fixture = Fixture::start(None).await;
    fixture.flags.set(CLIENT_REVIEW_GUIDE_FLAG, false).unwrap();
    let err = fixture
        .board
        .get_review_guide_stream(request(
            GetReviewGuideRequest {
                work_item_id: "task-1".into(),
                on_open: true,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unimplemented);
    assert!(fixture.runtime.opens().is_empty());
}

async fn read_document(client: &mut BoardServiceClient<Channel>, work_item_id: &str) -> Result<String, Box<Status>> {
    let mut stream = client
        .get_work_item_document_stream(request(
            GetWorkItemDocumentRequest {
                work_item_id: work_item_id.into(),
            },
            None,
        ))
        .await?
        .into_inner();
    let mut markdown = Vec::new();
    while let Some(chunk) = stream.message().await? {
        assert_eq!(chunk.offset, markdown.len() as u64);
        markdown.extend_from_slice(&chunk.markdown);
    }
    Ok(String::from_utf8(markdown).expect("utf-8 document"))
}

#[tokio::test]
async fn get_work_item_document_stream_delivers_a_document_above_the_unary_limit_whole() {
    use boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES;
    let mut fixture = Fixture::start(None).await;
    let markdown = "d".repeat(2 * MAX_REVIEW_GUIDE_MARKDOWN_BYTES);
    fixture.runtime.set_document("task-1", markdown.clone());

    assert_eq!(read_document(&mut fixture.board, "task-1").await.unwrap(), markdown);
}

#[tokio::test]
async fn get_work_item_document_stream_refuses_bad_callers_and_requests() {
    let mut fixture = Fixture::start(None).await;
    let code = |result: Result<String, Box<Status>>| result.unwrap_err().code();

    assert_eq!(
        code(read_document(&mut fixture.remote_board, "task-1").await),
        Code::Unauthenticated
    );
    assert_eq!(code(read_document(&mut fixture.board, "").await), Code::InvalidArgument);
    assert_eq!(code(read_document(&mut fixture.board, "task-1").await), Code::NotFound);
}

#[tokio::test]
async fn the_document_kill_switch_hides_the_fields_and_the_stream() {
    let mut fixture = Fixture::start(None).await;
    fixture.runtime.set_item(WorkItem {
        work_item_id: "task-1".into(),
        root_id: "task-1".into(),
        product_id: "prod-1".into(),
        document: Some(WorkItemDocument {
            path: "docs/plan.md".into(),
        }),
        review_guide_absence_reason: Some("No review guide was written.".into()),
        ..Default::default()
    });
    let get = || {
        request(
            GetWorkItemRequest {
                work_item_id: "task-1".into(),
            },
            None,
        )
    };

    let on = fixture.board.get_work_item(get()).await.unwrap().into_inner();
    assert!(on.document.is_some() && on.review_guide_absence_reason.is_some());

    fixture.flags.set(CLIENT_WORK_ITEM_DOCUMENT_FLAG, false).unwrap();
    let off = fixture.board.get_work_item(get()).await.unwrap().into_inner();
    assert_eq!(off.document, None);
    assert_eq!(off.review_guide_absence_reason, None);
    assert_eq!(
        read_document(&mut fixture.board, "task-1").await.unwrap_err().code(),
        Code::Unimplemented
    );
}

#[tokio::test]
async fn unknown_product_returns_not_found() {
    let mut fixture = Fixture::start(None).await;
    let err = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "missing-product".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
}

#[tokio::test]
async fn merge_when_ready_validates_authorizes_and_honors_kill_switch() {
    let mut fixture = Fixture::start(None).await;
    let mut card_with_merge = NavigatorCard {
        root_id: "task-1".into(),
        product_id: "prod-1".into(),
        title: "Merge test".into(),
        section: NavigatorSection::Ready.into(),
        sort_key: "0".into(),
        reason_label: "Review".into(),
        activities: vec![],
        pr_url: Some("https://github.com/spinyfin/mono/pull/1".into()),
        ci_status: "passing".into(),
        merge_readiness: "Merge: no conflicts".into(),
        short_id: Some(1),
        merge_readiness_tone: "good".into(),
        merge: Some(WorkItemMerge {
            attempt_id: String::new(),
            state: MergeState::None.into(),
            waiting_on: MergeWaitReason::Unspecified.into(),
            drop_reason: MergeDropReason::Unspecified.into(),
            detail: String::new(),
            can_merge: true,
            pr_head_sha: Some("sha-1".into()),
            refusal_reason: MergeRefusalReason::Unspecified.into(),
            refusal_detail: String::new(),
        }),
        owner_questions: vec![],
        human_driven: false,
        human_task_sort_key: None,
    };
    fixture.runtime.set_board("prod-1", 1, vec![card_with_merge.clone()]);
    fixture.runtime.set_item(WorkItem {
        work_item_id: "task-1".into(),
        root_id: "task-1".into(),
        product_id: "prod-1".into(),
        title: "Merge test".into(),
        description_markdown: "brief".into(),
        status: "in_review".into(),
        card: Some(card_with_merge.clone()),
        short_id: Some(1),
        review_guide: None,
        screenshots_available: false,
        owner_questions: vec![],
        document: None,
        review_guide_absence_reason: None,
    });

    // Unauthenticated remote device is rejected.
    let unauth = fixture
        .remote_board
        .merge_when_ready(request(
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-unauth".into(),
                expected_head_sha: "sha-1".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(unauth.code(), Code::Unauthenticated);

    // Malformed request (missing expected_head_sha) returns INVALID_ARGUMENT.
    let invalid = fixture
        .board
        .merge_when_ready(request(
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-invalid".into(),
                expected_head_sha: String::new(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(invalid.code(), Code::InvalidArgument);

    // Paired remote device passes attribution through to BoardRuntime.
    let paired = fixture.pair().await;
    let accepted = fixture
        .remote_board
        .merge_when_ready(request(
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-1".into(),
                expected_head_sha: "sha-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(accepted.outcome, i32::from(MergeOutcome::Accepted));
    assert_eq!(
        fixture.runtime.merges(),
        vec![(
            BoardWriteCaller::PairedDevice {
                device_id: paired.device_id.clone(),
            },
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-1".into(),
                expected_head_sha: "sha-1".into(),
            }
        )]
    );

    // Turning off the kill switch returns UNIMPLEMENTED and strips card.merge
    // from GetWorkItem and WatchNavigator.
    fixture.flags.set(CLIENT_MERGE_WHEN_READY_FLAG, false).unwrap();
    let disabled = fixture
        .remote_board
        .merge_when_ready(request(
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-2".into(),
                expected_head_sha: "sha-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(disabled.code(), Code::Unimplemented);

    let item = fixture
        .remote_board
        .get_work_item(request(
            GetWorkItemRequest {
                work_item_id: "task-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(item.card.unwrap().merge.is_none());

    let mut stream = fixture
        .remote_board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let first = stream.next().await.unwrap().unwrap();
    let Some(navigator_frame::Body::Snapshot(snap)) = first.body else {
        panic!("expected snapshot");
    };
    assert!(snap.cards[0].merge.is_none());

    card_with_merge.title = "Updated".into();
    fixture.runtime.set_board("prod-1", 2, vec![card_with_merge]);
    let _caught_up = stream.next().await.unwrap().unwrap();
    let delta = stream.next().await.unwrap().unwrap();
    let Some(navigator_frame::Body::Delta(d)) = delta.body else {
        panic!("expected delta");
    };
    assert!(d.upserted_cards[0].merge.is_none());
}

#[tokio::test]
async fn merge_when_ready_denies_local_worker_peer_and_revoked_device() {
    let (directory, db) = boss_work_db::test_support::open_db();
    let store = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(test_flags(directory.path().join("flags.toml")));
    let (_status, receiver) = watch::channel(EngineStatus {
        health: EngineHealth::Healthy as i32,
        engine_version: "test-engine".into(),
        ..Default::default()
    });
    let runtime = TestBoardRuntime::new();
    let tls = directory.path().join("tls");
    let server = ClientServer::start_with_coordinator(
        ClientServerStart::builder()
            .path(directory.path().join("engine.grpc.sock"))
            .config(
                ClientApiConfig::builder()
                    .listen("127.0.0.1:0")
                    .tls_dir(tls.clone())
                    .build(),
            )
            .fixture(true)
            .auth(store.clone())
            .flags(flags)
            .classify(Arc::new(|_| LocalPeerClass::Worker))
            .status(receiver)
            .board(runtime.clone())
            .build(),
    )
    .await
    .unwrap();
    let mut worker_board = BoardServiceClient::new(connect_unix(&server.local_path).await);
    assert_eq!(
        worker_board
            .start_work_item(request(
                StartWorkItemRequest {
                    work_item_id: "task-1".into()
                },
                None
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        worker_board
            .list_pending_work(request(
                ListPendingWorkRequest {
                    product_id: "prod-1".into()
                },
                None
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let denied = worker_board
        .merge_when_ready(request(
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-worker".into(),
                expected_head_sha: "sha-1".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    assert!(runtime.merges().is_empty());
    let worker_screenshots = worker_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(worker_screenshots.code(), Code::PermissionDenied);
    let worker_screenshot_fetch = worker_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_1".into(),
            },
            None,
        ))
        .await
        .unwrap_err();
    assert_eq!(worker_screenshot_fetch.code(), Code::PermissionDenied);

    let ca = std::fs::read(tls.join("ca.pem")).unwrap();
    let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
        .unwrap()
        .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut remote_session = SessionServiceClient::new(remote.clone());
    let mut remote_board = BoardServiceClient::new(remote);
    let invite = store.create_invite("Phone", now_epoch_s()).unwrap();
    let paired = remote_session
        .redeem_pairing_token(RedeemPairingTokenRequest {
            pairing_token: invite.secret.encode(),
            device_name: "Phone".into(),
            client_platform: "ios".into(),
            client_version: "1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    store.revoke_device(&paired.device_id, now_epoch_s()).unwrap();
    let revoked = remote_board
        .merge_when_ready(request(
            MergeWhenReadyRequest {
                work_item_id: "task-1".into(),
                client_request_id: "req-revoked".into(),
                expected_head_sha: "sha-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(revoked.code(), Code::Unauthenticated);
    assert!(runtime.merges().is_empty());
    let revoked_screenshots = remote_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(revoked_screenshots.code(), Code::Unauthenticated);
    let revoked_screenshot_fetch = remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(revoked_screenshot_fetch.code(), Code::Unauthenticated);
}

#[tokio::test]
async fn answer_owner_question_denies_local_worker_peer_and_revoked_device() {
    let (directory, db) = boss_work_db::test_support::open_db();
    let store = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(test_flags(directory.path().join("flags.toml")));
    let (_status, receiver) = watch::channel(EngineStatus {
        health: EngineHealth::Healthy as i32,
        engine_version: "test-engine".into(),
        ..Default::default()
    });
    let runtime = TestBoardRuntime::new();
    let tls = directory.path().join("tls");
    let server = ClientServer::start_with_coordinator(
        ClientServerStart::builder()
            .path(directory.path().join("engine.grpc.sock"))
            .config(
                ClientApiConfig::builder()
                    .listen("127.0.0.1:0")
                    .tls_dir(tls.clone())
                    .build(),
            )
            .fixture(true)
            .auth(store.clone())
            .flags(flags)
            .classify(Arc::new(|_| LocalPeerClass::Worker))
            .status(receiver)
            .board(runtime.clone())
            .build(),
    )
    .await
    .unwrap();
    let mut worker_board = BoardServiceClient::new(connect_unix(&server.local_path).await);
    let answer = AnswerOwnerQuestionRequest {
        question_id: "oq_worker".into(),
        answer: Some(OwnerQuestionAnswer {
            kind: Some(owner_question_answer::Kind::YesNo(true)),
        }),
    };
    let denied = worker_board
        .answer_owner_question(request(answer.clone(), None))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    assert!(runtime.answers().is_empty());

    let ca = std::fs::read(tls.join("ca.pem")).unwrap();
    let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
        .unwrap()
        .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut remote_session = SessionServiceClient::new(remote.clone());
    let mut remote_board = BoardServiceClient::new(remote);
    let invite = store.create_invite("Phone", now_epoch_s()).unwrap();
    let paired = remote_session
        .redeem_pairing_token(RedeemPairingTokenRequest {
            pairing_token: invite.secret.encode(),
            device_name: "Phone".into(),
            client_platform: "ios".into(),
            client_version: "1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    store.revoke_device(&paired.device_id, now_epoch_s()).unwrap();
    let revoked = remote_board
        .answer_owner_question(request(answer, Some(&paired.bearer_token)))
        .await
        .unwrap_err();
    assert_eq!(revoked.code(), Code::Unauthenticated);
    assert!(runtime.answers().is_empty());
}

#[tokio::test]
async fn answer_owner_question_kill_switch_off_returns_unimplemented() {
    let mut fixture = Fixture::start(None).await;
    fixture.flags.set(CLIENT_ANSWER_OWNER_QUESTIONS_FLAG, false).unwrap();
    let paired = fixture.pair().await;
    let denied = fixture
        .remote_board
        .answer_owner_question(request(
            AnswerOwnerQuestionRequest {
                question_id: "oq_flag".into(),
                answer: Some(OwnerQuestionAnswer {
                    kind: Some(owner_question_answer::Kind::YesNo(true)),
                }),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::Unimplemented);
    assert!(fixture.runtime.answers().is_empty());
}

#[tokio::test]
async fn answer_owner_question_missing_answer_is_invalid_argument() {
    let mut fixture = Fixture::start(None).await;
    let paired = fixture.pair().await;
    let denied = fixture
        .remote_board
        .answer_owner_question(request(
            AnswerOwnerQuestionRequest {
                question_id: "oq_missing".into(),
                answer: None,
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::InvalidArgument);
    assert!(fixture.runtime.answers().is_empty());
}

#[tokio::test]
async fn set_description_checklist_item_allows_paired_device_and_local_operator() {
    let mut fixture = Fixture::start(None).await;
    fixture.runtime.set_item(WorkItem {
        work_item_id: "task-1".into(),
        root_id: "task-1".into(),
        product_id: "prod-1".into(),
        title: "Checklist".into(),
        description_markdown: "- [ ] one\n".into(),
        status: "active".into(),
        ..Default::default()
    });
    let paired = fixture.pair().await;
    let tick = SetDescriptionChecklistItemRequest {
        work_item_id: "task-1".into(),
        line: 1,
        checked: true,
        seen_description: "- [ ] one\n".into(),
    };
    let phone_item = fixture
        .remote_board
        .set_description_checklist_item(request(tick.clone(), Some(&paired.bearer_token)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(phone_item.work_item_id, "task-1");

    let local_item = fixture
        .board
        .set_description_checklist_item(request(tick.clone(), None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(local_item.work_item_id, "task-1");

    let ticks = fixture.runtime.checklist_ticks();
    assert_eq!(ticks.len(), 2);
    assert_eq!(
        ticks[0].0,
        BoardWriteCaller::PairedDevice {
            device_id: paired.device_id
        }
    );
    assert_eq!(ticks[0].1, tick);
    assert!(matches!(ticks[1].0, BoardWriteCaller::LocalOperator { .. }));
    assert_eq!(ticks[1].1, tick);
}

#[tokio::test]
async fn set_description_checklist_item_denies_worker_peer_and_revoked_device() {
    let (directory, db) = boss_work_db::test_support::open_db();
    let store = ClientAuthStore::open(db).unwrap();
    let flags = Arc::new(test_flags(directory.path().join("flags.toml")));
    let (_status, receiver) = watch::channel(EngineStatus {
        health: EngineHealth::Healthy as i32,
        engine_version: "test-engine".into(),
        ..Default::default()
    });
    let runtime = TestBoardRuntime::new();
    let tls = directory.path().join("tls");
    let server = ClientServer::start_with_coordinator(
        ClientServerStart::builder()
            .path(directory.path().join("engine.grpc.sock"))
            .config(
                ClientApiConfig::builder()
                    .listen("127.0.0.1:0")
                    .tls_dir(tls.clone())
                    .build(),
            )
            .fixture(true)
            .auth(store.clone())
            .flags(flags)
            .classify(Arc::new(|_| LocalPeerClass::Worker))
            .status(receiver)
            .board(runtime.clone())
            .build(),
    )
    .await
    .unwrap();
    let mut worker_board = BoardServiceClient::new(connect_unix(&server.local_path).await);
    let tick = SetDescriptionChecklistItemRequest {
        work_item_id: "task-1".into(),
        line: 1,
        checked: true,
        seen_description: "- [ ] one\n".into(),
    };
    let denied = worker_board
        .set_description_checklist_item(request(tick.clone(), None))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied);
    assert!(runtime.checklist_ticks().is_empty());

    let ca = std::fs::read(tls.join("ca.pem")).unwrap();
    let remote = Endpoint::from_shared(format!("https://{}", server.remote_address.unwrap()))
        .unwrap()
        .tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut remote_session = SessionServiceClient::new(remote.clone());
    let mut remote_board = BoardServiceClient::new(remote);
    let invite = store.create_invite("Phone", now_epoch_s()).unwrap();
    let paired = remote_session
        .redeem_pairing_token(RedeemPairingTokenRequest {
            pairing_token: invite.secret.encode(),
            device_name: "Phone".into(),
            client_platform: "ios".into(),
            client_version: "1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    store.revoke_device(&paired.device_id, now_epoch_s()).unwrap();
    let revoked = remote_board
        .set_description_checklist_item(request(tick, Some(&paired.bearer_token)))
        .await
        .unwrap_err();
    assert_eq!(revoked.code(), Code::Unauthenticated);
    assert!(runtime.checklist_ticks().is_empty());
}

#[tokio::test]
async fn set_description_checklist_item_rejects_zero_line() {
    let mut fixture = Fixture::start(None).await;
    let paired = fixture.pair().await;
    let denied = fixture
        .remote_board
        .set_description_checklist_item(request(
            SetDescriptionChecklistItemRequest {
                work_item_id: "task-1".into(),
                line: 0,
                checked: true,
                seen_description: "- [ ] one\n".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code(), Code::InvalidArgument);
    assert!(fixture.runtime.checklist_ticks().is_empty());
}

#[tokio::test]
async fn dropping_screenshot_stream_stops_reading_and_releases_reader() {
    let mut fixture = Fixture::start(None).await;
    let byte_len = boss_protocol::ATTACHMENT_MAX_BYTES as usize;
    let metadata = ScreenshotMetadata {
        screenshot_id: "atc_drop".into(),
        execution_id: "exec-1".into(),
        work_item_id: "task-1".into(),
        caption: "Large capture".into(),
        media_type: "png".into(),
        pixel_width: 900,
        pixel_height: 1600,
        byte_len: byte_len as u64,
        source_name: "drop.png".into(),
        created_at: "1767225600".into(),
        reclaimed_at: None,
        revision_seq: None,
    };
    fixture
        .runtime
        .set_screenshots("task-1", vec![(metadata, vec![5u8; byte_len])]);
    let probe = Arc::new(ScreenshotReaderProbe::default());
    *fixture.runtime.screenshot_probe.lock().unwrap() = Some(Arc::clone(&probe));

    let paired = fixture.pair().await;
    let mut stream = fixture
        .remote_board
        .get_work_item_screenshot(request(
            GetWorkItemScreenshotRequest {
                work_item_id: "task-1".into(),
                screenshot_id: "atc_drop".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    let first = stream.message().await.unwrap().expect("first chunk");
    assert_eq!(first.offset, 0);
    assert!(first.screenshot.is_some());
    assert!(!first.eof);
    drop(stream);

    tokio::time::timeout(Duration::from_secs(5), async {
        while !probe.dropped.load(Ordering::SeqCst) {
            probe.dropped_notify.notified().await;
        }
    })
    .await
    .expect("reader must be dropped after stream cancellation");
    let reads_at_drop = probe.reads.load(Ordering::SeqCst);
    assert!(reads_at_drop >= 1);
    assert!(
        reads_at_drop < 128,
        "reader must stop well before EOF (reads={reads_at_drop})"
    );

    // Server continues serving subsequent requests normally.
    let listed = fixture
        .remote_board
        .list_work_item_screenshots(request(
            ListWorkItemScreenshotsRequest {
                work_item_id: "task-1".into(),
            },
            Some(&paired.bearer_token),
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.root_id, "task-1");
    assert_eq!(listed.current_revision_seq, Some(0));
    assert_eq!(listed.screenshots.len(), 1);
}

#[tokio::test]
async fn needs_attention_section_respects_old_client_filter_and_kill_switch() {
    let mut fixture = Fixture::start(None).await;
    let summary = OwnerQuestionSummary {
        question_id: "q-1".into(),
        work_item_id: "rev-1".into(),
        text: "Split this pull request?".into(),
        kind: OwnerQuestionKind::YesNo.into(),
        asked_at: "100".into(),
        preparing: false,
        content_version: "v1-abc".into(),
    };
    let full = OwnerQuestion {
        question_id: "q-1".into(),
        work_item_id: "rev-1".into(),
        text: "Split this pull request?".into(),
        kind: OwnerQuestionKind::YesNo.into(),
        asked_at: "100".into(),
        preparing: false,
        content_version: "v1-abc".into(),
        explanation: "Context:\nLarge explanation kept off the stream.".into(),
        run_summary: None,
        prerequisite_task: None,
        choices: vec![],
        choice_items: vec![],
        bulk_labels: vec![],
        option_labels: None,
        subject: None,
        scope_deferral: None,
        provenance: None,
        storage_kind: Some("worker".into()),
        execution_id: None,
        answer_choices: vec![],
    };
    let ready = card("r-1", NavigatorSection::Ready, "0-a", "Ready task");
    let mut asked = card("q-root", NavigatorSection::NeedsAttention, "0|100|q-root", "Asked task");
    asked.owner_questions = vec![summary.clone()];

    fixture
        .runtime
        .set_board("prod-1", 1, vec![ready.clone(), asked.clone()]);
    fixture.runtime.set_item(WorkItem {
        work_item_id: "q-root".into(),
        root_id: "q-root".into(),
        product_id: "prod-1".into(),
        title: "Asked task".into(),
        description_markdown: "Brief".into(),
        status: "blocked".into(),
        card: Some(asked.clone()),
        short_id: Some(9),
        review_guide: None,
        screenshots_available: false,
        owner_questions: vec![full.clone()],
        document: None,
        review_guide_absence_reason: None,
    });

    // Old phone sending empty sections only receives Ready and Working.
    let mut old_stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let Some(navigator_frame::Body::Snapshot(old_snap)) = next_frame(&mut old_stream).await.body else {
        panic!("expected snapshot");
    };
    assert_eq!(
        old_snap.cards.iter().map(|c| c.root_id.as_str()).collect::<Vec<_>>(),
        vec!["r-1"]
    );
    let _ = next_frame(&mut old_stream).await;

    // New phone explicitly requesting NeedsAttention receives both cards and full WorkItem.
    let mut new_stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![
                    NavigatorSection::Working.into(),
                    NavigatorSection::Ready.into(),
                    NavigatorSection::NeedsAttention.into(),
                ],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let Some(navigator_frame::Body::Snapshot(new_snap)) = next_frame(&mut new_stream).await.body else {
        panic!("expected snapshot");
    };
    assert_eq!(
        new_snap.cards.iter().map(|c| c.root_id.as_str()).collect::<Vec<_>>(),
        vec!["r-1", "q-root"]
    );
    assert_eq!(new_snap.cards[1].owner_questions, vec![summary]);
    let _ = next_frame(&mut new_stream).await;

    let item = fixture
        .board
        .get_work_item(request(
            GetWorkItemRequest {
                work_item_id: "q-root".into(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(item.owner_questions, vec![full]);

    // Turning off client_owner_questions strips NeedsAttention cards from live
    // deltas and strips owner_questions from GetWorkItem immediately.
    fixture.flags.set(CLIENT_OWNER_QUESTIONS_FLAG, false).unwrap();
    let mut updated_asked = asked.clone();
    updated_asked.title = "Asked task updated".into();
    fixture.runtime.set_board("prod-1", 2, vec![ready, updated_asked]);

    let Some(navigator_frame::Body::Delta(delta)) = next_frame(&mut new_stream).await.body else {
        panic!("expected delta");
    };
    assert!(delta.upserted_cards.is_empty());
    assert_eq!(delta.removed_root_ids, vec!["q-root"]);

    let disabled_item = fixture
        .board
        .get_work_item(request(
            GetWorkItemRequest {
                work_item_id: "q-root".into(),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(disabled_item.owner_questions.is_empty());
    let disabled_card = disabled_item.card.expect("card");
    assert!(disabled_card.owner_questions.is_empty());
    assert_eq!(disabled_card.section, NavigatorSection::Unspecified as i32);
}

#[tokio::test]
async fn disabled_owner_questions_keeps_human_task_cards_and_drops_question_cards() {
    let mut fixture = Fixture::start(None).await;
    let summary = OwnerQuestionSummary {
        question_id: "q-1".into(),
        work_item_id: "h-asked".into(),
        text: "Which window?".into(),
        kind: OwnerQuestionKind::YesNo.into(),
        asked_at: "100".into(),
        preparing: false,
        content_version: "v1".into(),
    };
    let human = |id: &str, sort_key: &str| {
        let mut human = card(id, NavigatorSection::NeedsAttention, sort_key, id);
        human.human_driven = true;
        human.human_task_sort_key = Some(sort_key.into());
        human
    };
    let plain = human("h-plain", "2|b");
    let mut asked_human = human("h-asked", "2|a");
    asked_human.sort_key = "0|100|h-asked".into();
    asked_human.owner_questions = vec![summary.clone()];
    // Human-driven, but only here for its question: not yet actionable.
    let mut question_only = card("q-only", NavigatorSection::NeedsAttention, "0|100|q-only", "Asked");
    question_only.human_driven = true;
    question_only.owner_questions = vec![summary];
    let cards = vec![plain.clone(), asked_human.clone(), question_only.clone()];
    fixture.runtime.set_board("prod-1", 1, cards);
    fixture.flags.set(CLIENT_OWNER_QUESTIONS_FLAG, false).unwrap();

    let mut stream = fixture
        .board
        .watch_navigator(request(
            WatchNavigatorRequest {
                product_id: "prod-1".into(),
                sections: vec![NavigatorSection::NeedsAttention.into()],
                resume_cursor: None,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    let Some(navigator_frame::Body::Snapshot(snapshot)) = next_frame(&mut stream).await.body else {
        panic!("expected snapshot");
    };
    let kept: Vec<_> = snapshot
        .cards
        .iter()
        .map(|c| (c.root_id.as_str(), c.sort_key.as_str(), c.owner_questions.len()))
        .collect();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!(kept.contains(&("h-plain", "2|b", 0)), "{kept:?}");
    assert!(kept.contains(&("h-asked", "2|a", 0)), "{kept:?}");
    let _ = next_frame(&mut stream).await;

    let mut updated = vec![plain, asked_human.clone(), question_only.clone()];
    for card in &mut updated {
        card.title = format!("{} updated", card.title);
    }
    fixture.runtime.set_board("prod-1", 2, updated);
    let Some(navigator_frame::Body::Delta(delta)) = next_frame(&mut stream).await.body else {
        panic!("expected delta");
    };
    let mut upserted: Vec<_> = delta
        .upserted_cards
        .iter()
        .map(|c| (c.root_id.as_str(), c.owner_questions.len()))
        .collect();
    upserted.sort_unstable();
    assert_eq!(upserted, vec![("h-asked", 0), ("h-plain", 0)]);
    assert_eq!(delta.removed_root_ids, vec!["q-only"]);

    for (root, section, sort_key) in [
        (asked_human, NavigatorSection::NeedsAttention, "2|a"),
        (question_only, NavigatorSection::Unspecified, "0|100|q-only"),
    ] {
        let id = root.root_id.clone();
        fixture.runtime.set_item(WorkItem {
            work_item_id: id.clone(),
            root_id: id.clone(),
            product_id: "prod-1".into(),
            card: Some(root),
            ..Default::default()
        });
        let item = fixture
            .board
            .get_work_item(request(GetWorkItemRequest { work_item_id: id }, None))
            .await
            .unwrap()
            .into_inner();
        let card = item.card.expect("card");
        assert_eq!(card.section, section as i32);
        assert_eq!(card.sort_key, sort_key);
        assert!(card.owner_questions.is_empty());
    }
}
