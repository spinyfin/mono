//! Thin startup adapter from engine state to the independent client router.

use super::*;
use boss_client_grpc::auth_interceptor::LocalPeerClass;
use boss_client_grpc::{ClientServer, EngineHealth, EngineStatus, ProductSummary, RunningServer};

pub(super) async fn start(
    state: Arc<ServerState>,
    socket: &std::path::Path,
    isolation: &IsolationPaths,
) -> Result<RunningServer> {
    let root = state.settings.path().parent().context("settings path has no parent")?;
    let config = boss_client_auth::ClientApiConfig::load_from(
        state.settings.get_string("client_api.listen").as_deref(),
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
    let session_id = state.allocate_session_id();
    let (closed_tx, mut closed_rx) = tokio::sync::oneshot::channel();
    let sink = Arc::new(SessionSink::new(closed_tx, state.metrics.clone()));
    state.topic_broker.register_session(&session_id, sink.clone()).await;
    state
        .topic_broker
        .subscribe(
            &session_id,
            &[TOPIC_ENGINE_HEALTH.to_owned(), TOPIC_WORK_PRODUCTS.to_owned()],
        )
        .await;
    let mut product_topics = Vec::new();
    let initial = refresh(&state, &session_id, &mut product_topics).await;
    let (status_tx, status_rx) = tokio::sync::watch::channel(initial);
    let started = ClientServer::start(
        path,
        config,
        isolation.is_test_fixture,
        auth,
        state.feature_flags.clone(),
        classify,
        status_rx,
    )
    .await;
    let server = match started {
        Ok(server) => server,
        Err(error) => {
            state.topic_broker.remove_session(&session_id).await;
            return Err(error);
        }
    };
    let mut shutdown = server.subscribe_shutdown();
    boss_task_scope::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = &mut closed_rx => break,
                next = sink.next_laned() => {
                    if next.is_none() { break; }
                    let next = refresh(&state, &session_id, &mut product_topics).await;
                    status_tx.send_if_modified(|current| {
                        if *current == next { return false; }
                        *current = next;
                        true
                    });
                }
            }
        }
        state.topic_broker.remove_session(&session_id).await;
    });
    Ok(server)
}

async fn refresh(state: &Arc<ServerState>, session_id: &str, topics: &mut Vec<String>) -> EngineStatus {
    let current = snapshot(state).await;
    let wanted: Vec<_> = current
        .products
        .iter()
        .map(|product| work_product_topic(&product.product_id))
        .collect();
    if *topics == wanted {
        return current;
    }
    let removed: Vec<_> = topics.iter().filter(|topic| !wanted.contains(topic)).cloned().collect();
    state.topic_broker.subscribe(session_id, &wanted).await;
    state.topic_broker.unsubscribe(session_id, &removed).await;
    *topics = wanted;
    // Close the read/subscribe race for product renames during startup or creation.
    snapshot(state).await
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
    let products = match state.work_db.list_products() {
        Ok(products) => products
            .into_iter()
            .map(|product| ProductSummary {
                product_id: product.id,
                name: product.name,
            })
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "client status product list unavailable");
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
