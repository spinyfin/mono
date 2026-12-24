//! Thin startup adapter from engine state to the independent client router.

use super::*;
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{ClientServer, ClientServerStart, EngineHealth, EngineStatus, ProductSummary, RunningServer};

pub(super) async fn start(
    state: Arc<ServerState>,
    socket: &std::path::Path,
    isolation: &IsolationPaths,
) -> Result<RunningServer> {
    let root = state.settings.path().parent().context("settings path has no parent")?;
    let config = boss_client_auth::ClientApiConfig::load_from(
        state
            .settings
            .get_string(boss_engine_runtime::settings::CLIENT_API_LISTEN_SETTING)
            .as_deref(),
        root,
        |key| std::env::var_os(key),
    )?
    .isolate_for_fixture(isolation.is_test_fixture, isolation.scoped_path("client-api-tls"));
    let path = isolation
        .scoped_path("grpc.sock")
        .unwrap_or_else(|| socket.with_file_name("engine.grpc.sock"));
    let auth = boss_client_auth::ClientAuthStore::open((*state.work_db).clone())?;
    let classifier = state.clone();
    let classify = Arc::new(move |pid| match classifier.classify_peer(Some(pid)) {
        PeerClass::Worker { .. } | PeerClass::Progression { .. } => LocalPeerClass::Worker,
        PeerClass::Coordinator | PeerClass::BackgroundCoordinator => LocalPeerClass::Coordinator,
        PeerClass::Other => LocalPeerClass::Operator,
    });
    let initial = snapshot(&state).await;
    let (status_tx, status_rx) = tokio::sync::watch::channel(initial);
    let server = ClientServer::start_with_coordinator(
        ClientServerStart::builder()
            .path(path)
            .config(config)
            .fixture(isolation.is_test_fixture)
            .auth(auth)
            .flags(state.feature_flags.clone())
            .classify(classify)
            .status(status_rx)
            .coordinator(Arc::new(super::super::coordinator_chat::AppCoordinatorRuntime {
                state: state.clone(),
            }))
            .build(),
    )
    .await?;
    let session_id = state.allocate_session_id();
    let (closed_tx, mut closed_rx) = tokio::sync::oneshot::channel();
    let sink = Arc::new(SessionSink::new(closed_tx, state.metrics.clone()));
    state.topic_broker.register_session(&session_id, sink.clone()).await;
    let mut shutdown = server.subscribe_shutdown();
    let mut watchers = server.subscribe_status_watchers();
    let topics = [TOPIC_ENGINE_HEALTH.to_owned(), TOPIC_WORK_PRODUCTS.to_owned()];
    boss_task_scope::spawn(async move {
        let mut subscribed = false;
        loop {
            let active = *watchers.borrow_and_update() > 0;
            if active && !subscribed {
                state.topic_broker.subscribe(&session_id, &topics).await;
                subscribed = true;
                publish_snapshot(&state, &status_tx).await;
            } else if !active && subscribed {
                state.topic_broker.unsubscribe(&session_id, &topics).await;
                subscribed = false;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = &mut closed_rx => break,
                changed = watchers.changed() => {
                    if changed.is_err() { break; }
                }
                next = sink.next_laned(), if subscribed => {
                    if next.is_none() { break; }
                    if *watchers.borrow() > 0 {
                        publish_snapshot(&state, &status_tx).await;
                    }
                }
            }
        }
        state.topic_broker.remove_session(&session_id).await;
    });
    Ok(server)
}

async fn publish_snapshot(state: &Arc<ServerState>, status_tx: &tokio::sync::watch::Sender<EngineStatus>) {
    let next = snapshot(state).await;
    status_tx.send_if_modified(|current| {
        if *current == next {
            return false;
        }
        *current = next;
        true
    });
}

async fn snapshot(state: &Arc<ServerState>) -> EngineStatus {
    let (post_start, health_unavailable) = match state.read_post_start_streaks().await {
        Ok(snapshot) => (snapshot, false),
        Err(error) => {
            tracing::warn!(%error, "client status health details unavailable");
            (Vec::new(), true)
        }
    };
    let report = build_engine_health_report_with_post_start(state, &post_start);
    let mut messages: Vec<_> = report.issues.iter().map(|issue| issue.title.clone()).collect();
    if health_unavailable {
        messages.push("Engine health details unavailable".to_owned());
    }
    let work_db = state.work_db.clone();
    let products = match tokio::task::spawn_blocking(move || work_db.list_products()).await {
        Ok(Ok(products)) => products
            .into_iter()
            .map(|product| ProductSummary {
                product_id: product.id,
                name: product.name,
            })
            .collect(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "client status product list unavailable");
            messages.push("Product list unavailable".to_owned());
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(%error, "client status product list task failed");
            messages.push("Product list unavailable".to_owned());
            Vec::new()
        }
    };
    EngineStatus {
        health: if messages.is_empty() {
            EngineHealth::Healthy
        } else {
            EngineHealth::Degraded
        } as i32,
        health_message: messages.join("; "),
        dispatch_paused: report.dispatch_paused,
        products,
        engine_version: report.engine_version,
    }
}
