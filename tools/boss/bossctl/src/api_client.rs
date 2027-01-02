//! Shared gRPC client for `bossctl` commands talking to `engine.grpc.sock`.
//!
//! Owns socket discovery, engine autostart (via `boss_client`), wait-budget
//! flags (`--no-retry`, `--engine-max-wait`, `BOSS_ENGINE_MAX_WAIT_SECS`),
//! descriptor-driven resend safety (`option idempotency_level`), error text,
//! missing-API-socket detection, and the distinct `DisabledByFlag` outcome.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use boss_client::{BossClient, Discovery, RetryPolicy};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol_client::DISABLED_FLAG_TRAILER;
use boss_protocol_client::MAX_FRAME_BYTES;
use boss_protocol_client::negotiate::{WIRE_EPOCH, WIRE_EPOCH_METADATA};
use boss_protocol_client::v1::board_service_client::BoardServiceClient;
use boss_protocol_client_operator::v1::merge_review_service_client::MergeReviewServiceClient;
use boss_protocol_client_operator::v1::runs_service_client::RunsServiceClient;
use boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient;
use boss_protocol_client_operator::v1::work_catalog_service_client::WorkCatalogServiceClient;
use hyper_util::rt::TokioIo;
use prost::Message;
use prost_types::FileDescriptorSet;
use prost_types::method_options::IdempotencyLevel;
use tokio::time::Instant;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

/// Smallest time one attempt is given, however little of the budget is left.
const MIN_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(250);
/// Time one attempt is given when retry is disabled, so it still cannot hang.
const NO_RETRY_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// Outcome of an operator gRPC call.
///
/// `DisabledByFlag` is the engine reporting that the operation is disabled by a
/// feature flag. Callers print the flag name and the `bossctl flags set <flag> on`
/// command and exit 1. Missing sockets, `UNIMPLEMENTED`, unreachable engines, and
/// all other errors return `Err`.
#[derive(Debug)]
pub(crate) enum ApiCallOutcome<T> {
    Ok(T),
    DisabledByFlag { flag: String, message: String },
}

/// Selects the `PermissionDenied` hint appended for a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionHint {
    OperatorOnly,
    CoordinatorAllowed,
}

/// Lookup table mapping `"/<package>.<Service>/<Method>"` to its protobuf
/// `idempotency_level`, decoded once from the Bazel-generated descriptors.
fn idempotency_table() -> &'static HashMap<String, IdempotencyLevel> {
    static TABLE: OnceLock<HashMap<String, IdempotencyLevel>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        for bytes in [
            boss_protocol_client::DESCRIPTOR_SET_BYTES,
            boss_protocol_client_operator::DESCRIPTOR_SET_BYTES,
        ] {
            let set = FileDescriptorSet::decode(bytes).expect("embedded FileDescriptorSet must decode");
            for file in &set.file {
                let package = file.package();
                for service in &file.service {
                    for method in &service.method {
                        let path = format!("/{package}.{}/{}", service.name(), method.name());
                        let level = method
                            .options
                            .as_ref()
                            .map(|opts| opts.idempotency_level())
                            .unwrap_or(IdempotencyLevel::IdempotencyUnknown);
                        map.insert(path, level);
                    }
                }
            }
        }
        map
    })
}

/// Read the protobuf `idempotency_level` option for a full gRPC method path.
pub(crate) fn method_idempotency(path: &str) -> IdempotencyLevel {
    idempotency_table()
        .get(path)
        .copied()
        .unwrap_or(IdempotencyLevel::IdempotencyUnknown)
}

fn is_retry_safe(level: IdempotencyLevel) -> bool {
    matches!(level, IdempotencyLevel::NoSideEffects | IdempotencyLevel::Idempotent)
}

/// Largest reply a list read accepts: the engine's frame limit, above the
/// client library's 4 MiB default.
pub(crate) const MAX_REPLY_BYTES: usize = 32 * 1024 * 1024;

/// The engine serves `<stem>.grpc.sock` beside its `<stem>.sock` frontend socket.
pub(crate) fn grpc_socket_path(frontend_socket: &Path) -> PathBuf {
    frontend_socket.with_extension("grpc.sock")
}

/// Wrap `body` with the negotiated wire-epoch metadata header.
pub(crate) fn request<T>(body: T) -> Request<T> {
    let mut request = Request::new(body);
    request.metadata_mut().insert(WIRE_EPOCH_METADATA, WIRE_EPOCH.into());
    request
}

/// Reusable client handle targeting one local engine gRPC socket.
pub(crate) struct ApiClient {
    socket: PathBuf,
    retry: RetryPolicy,
    permission_hint: PermissionHint,
}

impl ApiClient {
    /// Discover the local engine, autostart it when allowed (never from a
    /// worker session), wait up to the retry budget for it to be ready, and
    /// fail clearly if it is up but its API socket is missing.
    pub(crate) async fn connect(socket_path: &Option<String>, permission_hint: PermissionHint) -> Result<Self> {
        Self::connect_with(discover(socket_path.as_deref())?, permission_hint).await
    }

    /// One attempt against an already-running engine. Never autostarts: the
    /// app replaces the engine during `bossctl update`, so starting a new
    /// one here would race the relaunch.
    pub(crate) async fn try_connect_no_autostart(
        socket_path: &Option<String>,
        permission_hint: PermissionHint,
    ) -> Result<Option<Self>> {
        let discovery = discover(socket_path.as_deref())?
            .with_autostart(false)
            .with_retry_overrides(true, None);
        match Self::connect_with(discovery, permission_hint).await {
            Ok(client) => Ok(Some(client)),
            Err(_) => Ok(None),
        }
    }

    /// [`Self::connect`] for a command that also reads the state directory
    /// directly: `--state-root`, `BOSS_DB_PATH` and the socket overrides must
    /// all name the same engine.
    pub(crate) async fn connect_for_state(
        socket_path: &Option<String>,
        state_root: Option<&Path>,
        permission_hint: PermissionHint,
    ) -> Result<Self> {
        let target = engine_target(
            socket_path.as_deref(),
            state_root,
            std::env::var_os("BOSS_SOCKET_PATH").map(PathBuf::from).as_deref(),
            std::env::var_os("BOSS_DB_PATH").map(PathBuf::from).as_deref(),
        )?;
        match target {
            EngineTarget::Discover => Self::connect(socket_path, permission_hint).await,
            EngineTarget::InStateDir(socket) => {
                if !socket.exists() {
                    bail!(
                        "no engine socket at {}: the state directory override selects the engine in that directory. \
                         Start that engine, or drop the override.",
                        socket.display()
                    );
                }
                // Never start an engine for an overridden state directory: a
                // non-default socket would not serve that directory's database.
                let discovery = discover(socket.to_str())?.with_autostart(false);
                Self::connect_with(discovery, permission_hint).await
            }
        }
    }

    async fn connect_with(discovery: Discovery, permission_hint: PermissionHint) -> Result<Self> {
        let frontend_socket = PathBuf::from(&discovery.socket_path);
        let grpc_socket = grpc_socket_path(&frontend_socket);

        // Waits out an engine that is not ready yet, reports the wait, and
        // fails at once when autostart definitely failed.
        if let Err(error) = BossClient::connect(&discovery).await {
            bail!(
                "cannot reach the engine at {}: {error:#}. Is the engine running?",
                grpc_socket.display()
            );
        }

        // The engine binds `engine.sock` after attempting to bind
        // `engine.grpc.sock`. If the frontend socket accepts connections but
        // `engine.grpc.sock` is missing or refuses connections, report that
        // state directly without falling back to `state.db` or the legacy socket.
        if is_unix_socket_live(&frontend_socket).await && !is_unix_socket_live(&grpc_socket).await {
            bail!(
                "the engine is running at {}, but its client API socket {} is missing or unavailable. \
                 Check engine logs and restart the engine with `boss engine stop` \
                 (Boss.app starts a new one; without the app, run `boss engine start`).",
                frontend_socket.display(),
                grpc_socket.display()
            );
        }

        Ok(Self {
            socket: grpc_socket,
            retry: discovery.retry,
            permission_hint,
        })
    }

    /// Connect directly to a known gRPC socket path (used by unit tests).
    #[cfg(test)]
    pub(crate) fn for_grpc_socket(socket: PathBuf, retry: RetryPolicy, permission_hint: PermissionHint) -> Self {
        Self {
            socket,
            retry,
            permission_hint,
        }
    }

    pub(crate) fn channel(&self) -> Channel {
        let path = self.socket.clone();
        // Lazy, so a connection failure surfaces as the call's `Unavailable`
        // status and goes through the same retry/explain path as any other.
        Endpoint::from_static("http://localhost").connect_with_connector_lazy(tower::service_fn(move |_| {
            let path = path.clone();
            async move { tokio::net::UnixStream::connect(path).await.map(TokioIo::new) }
        }))
    }

    pub(crate) fn runs_client(&self) -> RunsServiceClient<Channel> {
        RunsServiceClient::new(self.channel()).max_decoding_message_size(MAX_FRAME_BYTES)
    }

    pub(crate) fn board_client(&self) -> BoardServiceClient<Channel> {
        BoardServiceClient::new(self.channel()).max_decoding_message_size(MAX_FRAME_BYTES)
    }

    pub(crate) fn work_catalog_client(&self) -> WorkCatalogServiceClient<Channel> {
        WorkCatalogServiceClient::new(self.channel()).max_decoding_message_size(MAX_FRAME_BYTES)
    }

    pub(crate) fn settings_client(&self) -> SettingsServiceClient<Channel> {
        SettingsServiceClient::new(self.channel()).max_decoding_message_size(MAX_FRAME_BYTES)
    }

    pub(crate) fn merge_review_client(&self) -> MergeReviewServiceClient<Channel> {
        MergeReviewServiceClient::new(self.channel()).max_decoding_message_size(MAX_FRAME_BYTES)
    }

    /// Invoke `method_path`, deciding resend behaviour strictly from the
    /// method's protobuf `idempotency_level` option. Returns `Err` for every
    /// failure except a kill-switch refusal carrying `x-boss-disabled-flag`.
    pub(crate) async fn call_outcome<T, F, Fut>(&self, method_path: &str, call: F) -> Result<ApiCallOutcome<T>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.call_outcome_with_error_text(method_path, call, false, TimeoutOverride::Default)
            .await
    }

    /// Preserve an existing command's domain-error text while retaining the
    /// shared transport, permission, retry, and disabled-by-flag handling.
    pub(crate) async fn call_domain<T, F, Fut>(&self, method_path: &str, call: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.unwrap_outcome(
            method_path,
            self.call_outcome_with_error_text(method_path, call, true, TimeoutOverride::Default)
                .await?,
        )
    }

    /// Like [`Self::call_domain`], but overrides the remaining
    /// response budget independently of `--no-retry` / `--engine-max-wait`.
    pub(crate) async fn call_domain_with_timeout<T, F, Fut>(
        &self,
        method_path: &str,
        response_timeout: Duration,
        call: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.unwrap_outcome(
            method_path,
            self.call_outcome_with_error_text(
                method_path,
                call,
                true,
                TimeoutOverride::RemainingBudget(response_timeout),
            )
            .await?,
        )
    }

    /// Like [`Self::call_domain`], but overrides the per-attempt
    /// timeout regardless of `--no-retry`. Use for long server-side operations
    /// that may wait on an internal lock.
    pub(crate) async fn call_domain_with_attempt_timeout<T, F, Fut>(
        &self,
        method_path: &str,
        attempt_timeout: Duration,
        call: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.unwrap_outcome(
            method_path,
            self.call_outcome_with_error_text(method_path, call, true, TimeoutOverride::PerAttempt(attempt_timeout))
                .await?,
        )
    }

    fn unwrap_outcome<T>(&self, method_path: &str, outcome: ApiCallOutcome<T>) -> Result<T> {
        match outcome {
            ApiCallOutcome::Ok(value) => Ok(value),
            ApiCallOutcome::DisabledByFlag { flag, message } => {
                Err(disabled_by_flag_error(method_path, &flag, &message))
            }
        }
    }

    async fn call_outcome_with_error_text<T, F, Fut>(
        &self,
        method_path: &str,
        call: F,
        preserve_domain_text: bool,
        timeout: TimeoutOverride,
    ) -> Result<ApiCallOutcome<T>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let level = method_idempotency(method_path);
        self.invoke_outcome(level, timeout, call).await.map_err(|status| {
            if preserve_domain_text
                && matches!(
                    status.code(),
                    Code::InvalidArgument | Code::NotFound | Code::AlreadyExists | Code::FailedPrecondition
                )
            {
                anyhow!(status.message().to_owned())
            } else {
                self.explain_for_method(method_path, level, *status)
            }
        })
    }

    /// Like [`Self::call_outcome`], but returns a non-disabled engine status
    /// unchanged so a caller can preserve its message.
    pub(crate) async fn call_outcome_with_status<T, F, Fut>(
        &self,
        method_path: &str,
        call: F,
    ) -> Result<ApiCallOutcome<T>, Box<Status>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        let level = method_idempotency(method_path);
        self.invoke_outcome(level, TimeoutOverride::Default, call).await
    }

    /// Preserve statuses while giving long provider operations a full attempt,
    /// including when automatic retries are disabled.
    pub(crate) async fn call_outcome_with_status_and_attempt_timeout<T, F, Fut>(
        &self,
        method_path: &str,
        attempt_timeout: Duration,
        call: F,
    ) -> Result<ApiCallOutcome<T>, Box<Status>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.invoke_outcome(
            method_idempotency(method_path),
            TimeoutOverride::PerAttempt(attempt_timeout),
            call,
        )
        .await
    }

    async fn invoke_outcome<T, F, Fut>(
        &self,
        level: IdempotencyLevel,
        timeout: TimeoutOverride,
        call: F,
    ) -> Result<ApiCallOutcome<T>, Box<Status>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        match invoke_with_policy_and_timeout(&self.retry, &self.socket, level, timeout, call).await {
            Ok(value) => Ok(ApiCallOutcome::Ok(value)),
            Err(status) => match disabled_flag_from_status(&status) {
                Some(flag) => Ok(ApiCallOutcome::DisabledByFlag {
                    flag,
                    message: status.message().to_owned(),
                }),
                None => Err(status),
            },
        }
    }

    /// Standard error rendering for a status returned by
    /// [`Self::call_outcome_with_status`].
    pub(crate) fn explain_call_status(&self, method_path: &str, status: Status) -> anyhow::Error {
        let level = method_idempotency(method_path);
        self.explain_for_method(method_path, level, status)
    }

    /// [`Self::call_domain`] for a read that requires a responding engine.
    pub(crate) async fn read<T, F, Fut>(&self, method_path: &str, call: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.call_domain(method_path, call).await
    }

    /// Call `method_path` and return `Ok(None)` only when the engine reports
    /// `client_operator_api` disabled. Domain `InvalidArgument` /
    /// `FailedPrecondition` (and similar) messages are preserved; every other
    /// status is rendered through [`Self::explain_call_status`].
    pub(crate) async fn try_operator_call<T, F, Fut>(&self, method_path: &str, call: F) -> Result<Option<T>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        take_operator_outcome(
            method_path,
            self.call_outcome_with_status(method_path, call).await,
            |status| self.domain_or_explained(method_path, status),
        )
    }

    fn domain_or_explained(&self, method_path: &str, status: Status) -> anyhow::Error {
        if status.code() == Code::PermissionDenied {
            let prefix = match method_path {
                "/boss.client.v1.SettingsService/SetFeatureFlag"
                | "/boss.client.v1.SettingsService/UnsetFeatureFlag" => Some("feature flag change refused"),
                "/boss.client.v1.SettingsService/SetDriverTrafficLevel"
                | "/boss.client.v1.SettingsService/SetDriverTrafficSplit"
                | "/boss.client.v1.SettingsService/SetDriverPacingOverride"
                | "/boss.client.v1.SettingsService/SetBedrockMaxWorkers" => {
                    Some("driver traffic split request refused")
                }
                _ => None,
            };
            if let Some(prefix) = prefix {
                return anyhow!("{prefix}: {}", status.message());
            }
        }
        if matches!(
            status.code(),
            Code::InvalidArgument | Code::NotFound | Code::AlreadyExists | Code::FailedPrecondition
        ) {
            anyhow!(status.message().to_owned())
        } else {
            self.explain_call_status(method_path, status)
        }
    }

    /// Convenience wrapper for operations with no fallback path.
    pub(crate) async fn call<T, F, Fut>(&self, method_path: &str, call: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Status>>,
    {
        self.unwrap_outcome(method_path, self.call_outcome(method_path, call).await?)
    }

    fn explain_for_method(&self, method_path: &str, level: IdempotencyLevel, status: Status) -> anyhow::Error {
        if matches!(status.code(), Code::Unavailable | Code::DeadlineExceeded) && !is_retry_safe(level) {
            return anyhow!(
                "outcome unknown: no reply from the engine at {} after the `{method_path}` request was sent ({}). \
                 The engine may or may not have applied it, and it is not safe to resend automatically \
                 (it could be applied twice). Check the current state before retrying.",
                self.socket.display(),
                status.message()
            );
        }
        self.explain(status)
    }

    fn explain(&self, status: Status) -> anyhow::Error {
        let message = status.message();
        match status.code() {
            Code::Unavailable => anyhow!(
                "cannot reach the engine at {}: {message}. Is the engine running?",
                self.socket.display()
            ),
            Code::DeadlineExceeded => anyhow!("the engine at {} did not respond: {message}", self.socket.display()),
            Code::PermissionDenied => match self.permission_hint {
                PermissionHint::OperatorOnly => anyhow!(
                    "engine refused: {message}. Run this from your own terminal, not from a Boss worker or coordinator session."
                ),
                PermissionHint::CoordinatorAllowed => anyhow!("engine refused: {message}."),
            },
            Code::Unimplemented => anyhow!("the running engine is older than this bossctl; restart it"),
            code => anyhow!("engine refused ({code:?}): {message}"),
        }
    }
}

/// Format a disabled-by-flag refusal from an older engine, naming the flag and
/// the command that turns it back on.
pub(crate) fn disabled_by_flag_error(method_path: &str, flag: &str, message: &str) -> anyhow::Error {
    anyhow!("engine disabled `{method_path}`: {message}; run `bossctl flags set {flag} on`")
}

/// `Ok(None)` only when the engine refused because `client_operator_api` is
/// off — those commands fall back to the older frontend socket. Any other
/// disabled flag stays an error. Engine statuses are mapped by `map_status`.
pub(crate) fn take_operator_outcome<T>(
    method_path: &str,
    outcome: Result<ApiCallOutcome<T>, Box<Status>>,
    map_status: impl FnOnce(Status) -> anyhow::Error,
) -> Result<Option<T>> {
    match outcome {
        Ok(ApiCallOutcome::Ok(value)) => Ok(Some(value)),
        Ok(ApiCallOutcome::DisabledByFlag { flag, message: _ }) if flag == CLIENT_OPERATOR_API_FLAG => Ok(None),
        Ok(ApiCallOutcome::DisabledByFlag { flag, message }) => {
            Err(disabled_by_flag_error(method_path, &flag, &message))
        }
        Err(status) => Err(map_status(*status)),
    }
}

/// FailedPrecondition wrapping used by dispatch, focus, concurrency, and
/// selected-product so API errors match `typed_rpc_reply`.
pub(crate) fn operator_rpc_error(op: &str, api: &ApiClient, method_path: &str, status: Status) -> anyhow::Error {
    if status.code() == Code::FailedPrecondition {
        anyhow!("engine rejected {op}: {}", status.message())
    } else {
        api.explain_call_status(method_path, status)
    }
}

/// Extract the kill-switch flag name iff `status` represents a disabled-by-flag
/// refusal (`FAILED_PRECONDITION` with a non-empty `x-boss-disabled-flag` trailer).
pub(crate) fn disabled_flag_from_status(status: &Status) -> Option<String> {
    if status.code() != Code::FailedPrecondition {
        return None;
    }
    let raw = status.metadata().get(DISABLED_FLAG_TRAILER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(raw.to_owned())
}

async fn is_unix_socket_live(path: &Path) -> bool {
    tokio::net::UnixStream::connect(path).await.is_ok()
}

fn discover(socket_path: Option<&str>) -> Result<Discovery> {
    let (no_retry, max_wait) = super::retry_overrides();
    Ok(Discovery::from_env(socket_path)
        .context("resolving engine discovery profile")?
        .with_retry_overrides(no_retry, max_wait))
}

/// Which engine a command with state-directory overrides must talk to.
#[derive(Debug, PartialEq, Eq)]
enum EngineTarget {
    /// No state override, or it agrees with the chosen socket.
    Discover,
    /// Only the state directory was chosen: use the engine socket inside it.
    InStateDir(PathBuf),
}

/// Reconcile the socket and state overrides. A command-line flag beats the
/// environment variable for the same thing, and `--state-root` also beats
/// `BOSS_SOCKET_PATH`. Targets in different directories are refused.
fn engine_target(
    socket_flag: Option<&str>,
    state_root: Option<&Path>,
    env_socket: Option<&Path>,
    env_db: Option<&Path>,
) -> Result<EngineTarget> {
    let (state_dir, state_name) = match (state_root, env_db) {
        (Some(root), _) => (root.to_path_buf(), "--state-root"),
        (None, Some(db)) => (parent_dir(db), "BOSS_DB_PATH"),
        (None, None) => return Ok(EngineTarget::Discover),
    };
    let socket = match socket_flag {
        Some(path) => Some((Path::new(path), "--socket-path")),
        None if state_root.is_none() => env_socket.map(|path| (path, "BOSS_SOCKET_PATH")),
        None => None,
    };
    let Some((socket, socket_name)) = socket else {
        if state_root.is_none()
            && let Some(db) = env_db
            && db.file_name() != Some(std::ffi::OsStr::new("state.db"))
        {
            bail!(
                "BOSS_DB_PATH names {}, not state.db. The client API would answer from the engine in \
                 that directory instead of this file; pass --socket-path for the engine that owns \
                 that file, or point BOSS_DB_PATH at its state.db.",
                db.display()
            );
        }
        return Ok(EngineTarget::InStateDir(state_dir.join("engine.sock")));
    };
    let resolved = |dir: &Path| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if resolved(&parent_dir(socket)) != resolved(&state_dir) {
        bail!(
            "conflicting targets: {socket_name} {} and {state_name} (state directory {}) name different engines. \
             Pass only one of them, or make them agree.",
            socket.display(),
            state_dir.display()
        );
    }
    Ok(EngineTarget::Discover)
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

#[cfg(test)]
pub(crate) async fn invoke_with_policy<T, F, Fut>(
    retry: &RetryPolicy,
    socket: &Path,
    level: IdempotencyLevel,
    call: F,
) -> Result<T, Box<Status>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Status>>,
{
    invoke_with_policy_and_timeout(retry, socket, level, TimeoutOverride::Default, call).await
}

/// How a caller overrides the default per-call wait.
#[derive(Clone, Copy)]
enum TimeoutOverride {
    /// Use `--no-retry` / `--engine-max-wait` as usual.
    Default,
    /// One remaining budget shared across attempts (host provisioning).
    RemainingBudget(Duration),
    /// Fixed timeout for every attempt (long on-demand retention).
    PerAttempt(Duration),
}

/// Run `call`, retrying transient statuses with exponential backoff and jitter
/// only when the method's protobuf `idempotency_level` allows resending.
/// `TimeoutOverride::RemainingBudget` replaces both `retry.max_wait` and the
/// no-retry attempt timeout with one shrinking budget. `PerAttempt` uses a
/// fixed timeout on every attempt. Otherwise `retry.max_wait` applies when
/// retry is enabled, or the no-retry attempt timeout. An attempt that
/// outlives the budget ends the call with `DeadlineExceeded` and is never
/// resent.
async fn invoke_with_policy_and_timeout<T, F, Fut>(
    retry: &RetryPolicy,
    socket: &Path,
    level: IdempotencyLevel,
    timeout: TimeoutOverride,
    mut call: F,
) -> Result<T, Box<Status>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, Status>>,
{
    let retry_safe = is_retry_safe(level);
    let started = Instant::now();
    let mut attempt: u32 = 0;
    let mut last_notice: Option<Instant> = None;
    loop {
        let budget = match timeout {
            TimeoutOverride::RemainingBudget(timeout) => {
                timeout.saturating_sub(started.elapsed()).max(MIN_ATTEMPT_TIMEOUT)
            }
            TimeoutOverride::PerAttempt(timeout) => timeout,
            TimeoutOverride::Default if retry.is_enabled() => retry
                .max_wait
                .saturating_sub(started.elapsed())
                .max(MIN_ATTEMPT_TIMEOUT),
            TimeoutOverride::Default => NO_RETRY_ATTEMPT_TIMEOUT,
        };
        let pending = call();
        let outcome = tokio::time::timeout(budget, async {
            tokio::pin!(pending);
            loop {
                match tokio::time::timeout(retry.notice_interval, &mut pending).await {
                    Ok(result) => return result,
                    Err(_) => retry.notices.emit(&format!(
                        "boss: still waiting for the engine at {} to respond ({}s so far)",
                        socket.display(),
                        started.elapsed().as_secs()
                    )),
                }
            }
        })
        .await;
        let Ok(result) = outcome else {
            return Err(Box::new(Status::deadline_exceeded(format!(
                "no response after {:.1}s",
                started.elapsed().as_secs_f64()
            ))));
        };
        match result {
            Err(status)
                if retry_safe
                    && retry.is_enabled()
                    && matches!(status.code(), Code::Unavailable | Code::ResourceExhausted) =>
            {
                let elapsed = started.elapsed();
                if elapsed >= retry.max_wait {
                    return Err(Box::new(status));
                }
                let remaining = retry.max_wait - elapsed;
                if last_notice.is_none_or(|at| at.elapsed() >= retry.notice_interval) {
                    retry.notices.emit(&format!(
                        "boss: engine not ready at {} ({}); retrying for up to {}s more",
                        socket.display(),
                        status.message(),
                        remaining.as_secs()
                    ));
                    last_notice = Some(Instant::now());
                }
                let base = boss_backoff::exponential_delay(retry.initial_delay, retry.max_delay, attempt);
                let delay = boss_backoff::equal_jitter(base).min(remaining);
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            result => return result.map_err(Box::new),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use boss_protocol_client_operator::v1::GetProjectPlanRequest;
    use boss_protocol_client_operator::v1::work_catalog_service_client::WorkCatalogServiceClient;

    use super::*;

    const GET_PROJECT_PLAN_PATH: &str = "/boss.client.v1.WorkCatalogService/GetProjectPlan";

    fn fast_retry(max_wait: Duration) -> RetryPolicy {
        RetryPolicy::default()
            .with_max_wait(max_wait)
            .with_delays(Duration::from_millis(5), Duration::from_millis(20))
            .with_notices(boss_client::NoticeSink::silent())
    }

    #[test]
    fn every_described_method_resolves_to_its_declared_idempotency_level() {
        let mut seen = std::collections::HashSet::new();
        for bytes in [
            boss_protocol_client::DESCRIPTOR_SET_BYTES,
            boss_protocol_client_operator::DESCRIPTOR_SET_BYTES,
        ] {
            let set = FileDescriptorSet::decode(bytes).unwrap();
            for file in &set.file {
                for service in &file.service {
                    for method in &service.method {
                        let path = format!("/{}.{}/{}", file.package(), service.name(), method.name());
                        let declared = method.options.clone().unwrap_or_default().idempotency_level();
                        assert_eq!(method_idempotency(&path), declared, "{path}");
                        seen.insert(declared);
                    }
                }
            }
        }
        // Guards against descriptors built without their options.
        assert!(seen.contains(&IdempotencyLevel::NoSideEffects), "{seen:?}");
        assert_eq!(
            method_idempotency("/boss.client.v1.WorkCatalogService/DoesNotExist"),
            IdempotencyLevel::IdempotencyUnknown
        );
    }

    #[tokio::test]
    async fn operator_fallback_only_accepts_the_operator_api_switch() {
        let client = ApiClient::for_grpc_socket(
            PathBuf::from("/tmp/missing.grpc.sock"),
            fast_retry(Duration::from_secs(1)),
            PermissionHint::CoordinatorAllowed,
        );
        for flag in [CLIENT_OPERATOR_API_FLAG, "another_switch"] {
            let result = client
                .try_operator_call::<(), _, _>("/boss.client.v1.SettingsService/SetFeatureFlag", || async {
                    let mut status = Status::failed_precondition("disabled");
                    status
                        .metadata_mut()
                        .insert(DISABLED_FLAG_TRAILER, flag.parse().unwrap());
                    Err(status)
                })
                .await;
            if flag == CLIENT_OPERATOR_API_FLAG {
                assert_eq!(result.unwrap(), None);
            } else {
                assert!(result.unwrap_err().to_string().contains(flag));
            }
        }
    }

    #[test]
    fn disabled_flag_requires_failed_precondition_and_trailer() {
        let mut status = Status::failed_precondition("disabled");
        status
            .metadata_mut()
            .insert(DISABLED_FLAG_TRAILER, "client_operator_api".parse().unwrap());
        assert_eq!(
            disabled_flag_from_status(&status).as_deref(),
            Some("client_operator_api")
        );

        let bare = Status::failed_precondition("missing wire epoch");
        assert_eq!(disabled_flag_from_status(&bare), None);

        let mut wrong_code = Status::unimplemented("old engine");
        wrong_code
            .metadata_mut()
            .insert(DISABLED_FLAG_TRAILER, "client_operator_api".parse().unwrap());
        assert_eq!(disabled_flag_from_status(&wrong_code), None);
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_idempotency_is_never_retried_and_reports_outcome_unknown() {
        let calls = AtomicU32::new(0);
        let client = ApiClient::for_grpc_socket(
            PathBuf::from("/tmp/missing.grpc.sock"),
            fast_retry(Duration::from_secs(1)),
            PermissionHint::CoordinatorAllowed,
        );
        let err = client
            .call_outcome::<(), _, _>("/boss.client.v1.WorkCatalogService/UnknownMutation", || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(Status::unavailable("connection reset")) }
            })
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(err.contains("outcome unknown"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn retry_safe_statuses_respect_wait_budget() {
        let calls = AtomicU32::new(0);
        let result: Result<(), Box<Status>> = invoke_with_policy(
            &fast_retry(Duration::from_millis(25)),
            Path::new("/tmp/engine.grpc.sock"),
            IdempotencyLevel::NoSideEffects,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(Status::resource_exhausted("busy")) }
            },
        )
        .await;
        assert_eq!(result.unwrap_err().code(), Code::ResourceExhausted);
        assert!(calls.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn grpc_socket_sits_beside_frontend_socket() {
        assert_eq!(
            grpc_socket_path(Path::new("/a b/engine.sock")),
            Path::new("/a b/engine.grpc.sock")
        );
    }

    fn capturing(retry: RetryPolicy) -> (RetryPolicy, Arc<Mutex<Vec<String>>>) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let notices = boss_client::NoticeSink::new(move |line| sink.lock().unwrap().push(line.to_owned()));
        (retry.with_notices(notices), lines)
    }

    #[tokio::test(start_paused = true)]
    async fn retries_are_reported_as_notices() {
        let (retry, lines) = capturing(fast_retry(Duration::from_millis(50)));
        let _: Result<(), Box<Status>> = invoke_with_policy(
            &retry,
            Path::new("/tmp/engine.grpc.sock"),
            IdempotencyLevel::NoSideEffects,
            || async { Err(Status::unavailable("starting")) },
        )
        .await;
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("retrying"), "{lines:?}");
    }

    #[tokio::test]
    async fn waits_for_an_engine_that_becomes_ready_after_the_start_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let mut discovery = Discovery::from_env(socket.to_str()).unwrap();
        discovery.pid_file_path = dir.path().join("engine.pid").to_string_lossy().into_owned();
        discovery.control_token_path = dir.path().join("engine.token");
        discovery.worker_environment = false;
        discovery.autostart = true;
        discovery.start_timeout = Duration::from_millis(50);
        discovery.retry = fast_retry(Duration::from_secs(30));
        // A stand-in engine process that stays alive and never serves.
        discovery.engine = boss_client::EngineCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "exec sleep 2".into()],
            source: "test".into(),
            attempted: Vec::new(),
        };
        let path = socket.clone();
        let engine = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let grpc = tokio::net::UnixListener::bind(grpc_socket_path(&path)).unwrap();
            let frontend = tokio::net::UnixListener::bind(&path).unwrap();
            loop {
                tokio::select! {
                    _ = grpc.accept() => {}
                    _ = frontend.accept() => {}
                }
            }
        });

        let client = ApiClient::connect_with(discovery, PermissionHint::OperatorOnly).await;
        engine.abort();
        assert_eq!(client.unwrap().socket, grpc_socket_path(&socket));
    }

    #[tokio::test]
    async fn a_server_that_never_responds_is_bounded_by_the_budget_and_not_resent() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.grpc.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let accepted = Arc::new(AtomicU32::new(0));
        let count = accepted.clone();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                held.push(stream);
            }
        });
        let client = ApiClient::for_grpc_socket(
            socket,
            fast_retry(Duration::from_millis(500)),
            PermissionHint::CoordinatorAllowed,
        );
        let stub = WorkCatalogServiceClient::new(client.channel());

        for (path, expected) in [
            (GET_PROJECT_PLAN_PATH, "did not respond"),
            ("/boss.client.v1.WorkCatalogService/UnknownMutation", "outcome unknown"),
        ] {
            let before = accepted.load(Ordering::SeqCst);
            let result = tokio::time::timeout(
                Duration::from_secs(20),
                client.call_outcome(path, || {
                    let mut stub = stub.clone();
                    let body = GetProjectPlanRequest::default();
                    async move { stub.get_project_plan(request(body)).await }
                }),
            )
            .await
            .expect("the call must end by itself");
            let error = result.map(|_| ()).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(accepted.load(Ordering::SeqCst) <= before + 1, "{path} was resent");
        }
        server.abort();
    }

    #[test]
    fn state_overrides_select_their_engine_or_conflict() {
        let a = Path::new("/nonexistent/a");
        let db = a.join("state.db");
        let target = |flag, root, env_socket, env_db| engine_target(flag, root, env_socket, env_db);
        assert_eq!(target(None, None, None, None).unwrap(), EngineTarget::Discover);
        assert_eq!(
            target(None, Some(a), Some(Path::new("/nonexistent/b/engine.sock")), None).unwrap(),
            EngineTarget::InStateDir(a.join("engine.sock"))
        );
        assert_eq!(
            target(None, None, None, Some(&db)).unwrap(),
            EngineTarget::InStateDir(a.join("engine.sock"))
        );
        let backup_db = a.join("backup.db");
        let error = target(None, None, None, Some(&backup_db)).unwrap_err().to_string();
        assert!(error.contains("BOSS_DB_PATH"), "{error}");
        assert!(error.contains("--socket-path"), "{error}");
        assert_eq!(
            target(None, Some(a), None, Some(&backup_db)).unwrap(),
            EngineTarget::InStateDir(a.join("engine.sock"))
        );
        assert_eq!(
            target(Some("/nonexistent/a/engine.sock"), None, None, Some(&backup_db)).unwrap(),
            EngineTarget::Discover
        );
        assert_eq!(
            target(Some("/nonexistent/a/engine.sock"), Some(a), None, None).unwrap(),
            EngineTarget::Discover
        );
        for conflict in [
            target(Some("/nonexistent/b/engine.sock"), Some(a), None, None),
            target(Some("/nonexistent/b/engine.sock"), None, None, Some(&db)),
            target(None, None, Some(Path::new("/nonexistent/b/engine.sock")), Some(&db)),
        ] {
            let error = conflict.unwrap_err().to_string();
            assert!(error.contains("conflicting targets"), "{error}");
        }
    }
}
