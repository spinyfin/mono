//! What the operator reads share: their caller policy, running the database
//! work off the async threads, and how a failure is reported.

use std::fmt::Display;
use std::sync::Arc;

use boss_client_grpc::auth_interceptor::CallerIdentity;
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{CoordinatorAccess, FrontendEvent};
use boss_protocol_client_convert::ConvertError;
use boss_work_db::WorkDb;
use tonic::{Request, Response, Status};

use crate::OperatorRuntime;

/// The policy of a local-only read that the coordinator may make.
pub(crate) const fn read_policy(path: &'static str) -> MethodPolicy {
    MethodPolicy {
        path,
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: None,
    }
}

/// Local operator read gated by `client_operator_api`.
pub(crate) const fn operator_read(path: &'static str) -> MethodPolicy {
    MethodPolicy {
        path,
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: true,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    }
}

/// Local operator write gated by `client_operator_api`.
pub(crate) const fn operator_write(path: &'static str) -> MethodPolicy {
    MethodPolicy {
        path,
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read: false,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    }
}

/// Request-backed operations defer coordinator admission to the legacy request rules.
/// The outer layer still refuses workers and devices before checking the switch.
pub(crate) const fn operator_request(path: &'static str) -> MethodPolicy {
    MethodPolicy {
        local_access: LocalAccess::AnyNonWorker,
        ..operator_write(path)
    }
}

/// Local-only operator RPC gated by `client_operator_api`.
pub(crate) const fn gated_policy(path: &'static str, is_read: bool) -> MethodPolicy {
    MethodPolicy {
        path,
        auth_mode: AuthMode::Standard,
        device_allowed: false,
        local_access: LocalAccess::CoordinatorPolicy {
            access: CoordinatorAccess::Allow,
            is_read,
        },
        kill_switch: Some(CLIENT_OPERATOR_API_FLAG),
    }
}

pub(crate) fn caller_peer_pid<T>(request: &Request<T>) -> Option<i32> {
    match request.extensions().get::<CallerIdentity>() {
        Some(CallerIdentity::LocalUnix { credentials, .. }) => credentials.pid,
        _ => None,
    }
}

pub(crate) fn convert_failed(error: ConvertError) -> Box<Status> {
    Box::new(Status::invalid_argument(error.to_string()))
}

pub(crate) fn unexpected_event(context: &str, event: &FrontendEvent) -> Box<Status> {
    Box::new(Status::internal(format!("unexpected {context} response: {event:?}")))
}

/// Map a worker-tier refusal or engine error onto the same prefixes the
/// older-socket commands print; leave success events for the caller.
pub(crate) fn engine_error(refused: &str, failed: &str, event: FrontendEvent) -> Result<FrontendEvent, Box<Status>> {
    match event {
        FrontendEvent::WorkerTierDenied { denial } => Err(Box::new(Status::failed_precondition(format!(
            "{refused}: {}",
            denial.message
        )))),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(Box::new(Status::failed_precondition(format!("{failed}: {message}"))))
        }
        other => Ok(other),
    }
}
/// Run one read against its own database connection on a blocking thread.
/// The error stays boxed to keep it under clippy's `result_large_err` limit;
/// handlers unbox it at the wire boundary.
pub(crate) async fn read<T: Send + 'static>(
    runtime: &Arc<dyn OperatorRuntime>,
    query: impl FnOnce(WorkDb) -> Result<T, Box<Status>> + Send + 'static,
) -> Result<Response<T>, Box<Status>> {
    let runtime = runtime.clone();
    let response = tokio::task::spawn_blocking(move || query(runtime.read_db()?))
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
    Ok(Response::new(response))
}

/// Reports stored state that could not be read as `context: cause chain`.
pub(crate) fn read_failed<E: Display>(context: &'static str) -> impl FnOnce(E) -> Box<Status> {
    move |error| {
        tracing::error!("operator read failed: {context}: {error:#}");
        Box::new(Status::internal(format!("{context}: {error:#}")))
    }
}

/// Resolve a canonical or friendly work-item reference.
pub(crate) fn resolve_work_item(db: &WorkDb, reference: &str) -> Result<String, Box<Status>> {
    db.resolve_work_item_ref_strict(reference).map_err(|error| {
        let message = error.to_string();
        if message.contains(boss_protocol::WORK_ITEM_ID_NOT_FOUND_MARKER) {
            Box::new(Status::not_found(message))
        } else {
            Box::new(Status::invalid_argument(message))
        }
    })
}
