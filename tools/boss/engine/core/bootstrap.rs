//! Native credential composition above the app and runtime compile boundaries.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use boss_engine_runtime::cli::Cli;
use boss_engine_runtime::config::RuntimeConfig;
use boss_engine_runtime::external_tracker::github_oauth;
use boss_engine_runtime::merge_poller::MergeProbe;

// Explicit facade: never glob-re-export `boss_engine_app::app`, which would
// leak `test_api` as `boss_engine::app::test_api` to engine_lib consumers.
pub use boss_engine_app::app::{
    AppChannelHealth, AppChannelHealthSnapshot, BgCoordinatorOverrides, BrokerExecutionPublisher, CaptureRuntime,
    CaptureSubmitSpec, CaptureTransportError, Credentials, Dispatch, LEGACY_PID_PATH, LEGACY_SOCKET_PATH, PeerClass,
    RpcTier, SendToAppError, ServeDependencies, ServeOverrides, ServerStateOverrides, default_pid_path,
    default_socket_path, isolation, process_is_alive,
};

fn native_credentials() -> Credentials {
    Credentials {
        github: Arc::new(boss_keychain::KeychainStore::new(
            github_oauth::KEYCHAIN_SERVICE,
            github_oauth::KEYCHAIN_ACCOUNT,
            github_oauth::FILE_FALLBACK_NAME,
        )),
        trunk: Arc::new(boss_keychain::KeychainStore::new(
            boss_trunk_auth::KEYCHAIN_SERVICE,
            boss_trunk_auth::KEYCHAIN_ACCOUNT,
            boss_trunk_auth::FILE_FALLBACK_NAME,
        )),
    }
}

/// Start the engine with the platform credential backends.
pub async fn run(cli: Cli) -> Result<()> {
    boss_engine_app::app::run(cli, native_credentials()).await
}

/// Serve the production app through the same composition path as the executable.
pub async fn serve(
    cfg: Arc<RuntimeConfig>,
    socket_path: PathBuf,
    pid_file_path: Option<PathBuf>,
    events_socket_path: Option<PathBuf>,
    control_token_path: Option<PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
) -> Result<()> {
    serve_with_overrides(
        cfg,
        socket_path,
        pid_file_path,
        events_socket_path,
        control_token_path,
        watched_parent_pid,
        ServeOverrides::default(),
    )
    .await
}

/// Serve with a fixture merge probe and the production credential composition.
pub async fn serve_with_merge_probe(
    cfg: Arc<RuntimeConfig>,
    socket_path: PathBuf,
    pid_file_path: Option<PathBuf>,
    events_socket_path: Option<PathBuf>,
    control_token_path: Option<PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
    merge_probe: Option<Arc<dyn MergeProbe>>,
) -> Result<()> {
    serve_with_overrides(
        cfg,
        socket_path,
        pid_file_path,
        events_socket_path,
        control_token_path,
        watched_parent_pid,
        ServeOverrides {
            merge_probe,
            ..Default::default()
        },
    )
    .await
}

/// Serve with explicit collaborators while retaining native credential construction.
pub async fn serve_with_overrides(
    cfg: Arc<RuntimeConfig>,
    socket_path: PathBuf,
    pid_file_path: Option<PathBuf>,
    events_socket_path: Option<PathBuf>,
    control_token_path: Option<PathBuf>,
    watched_parent_pid: Option<libc::pid_t>,
    overrides: ServeOverrides,
) -> Result<()> {
    boss_engine_app::app::serve_with_overrides(
        cfg,
        socket_path,
        pid_file_path,
        events_socket_path,
        control_token_path,
        watched_parent_pid,
        ServeDependencies {
            overrides,
            credentials: native_credentials(),
        },
    )
    .await
}
