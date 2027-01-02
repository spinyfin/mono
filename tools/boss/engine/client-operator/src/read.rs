//! What the operator reads share: their caller policy, running the database
//! work off the async threads, and how a failure is reported.

use std::fmt::Display;
use std::sync::Arc;

use boss_client_grpc::auth_interceptor::CallerIdentity;
use boss_client_grpc::{AuthMode, LocalAccess, MethodPolicy};
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{CoordinatorAccess, FrontendEvent};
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

pub(crate) fn caller_peer_pid<T>(request: &Request<T>) -> Option<i32> {
    match request.extensions().get::<CallerIdentity>() {
        Some(CallerIdentity::LocalUnix { credentials, .. }) => credentials.pid,
        _ => None,
    }
}

/// Map engine-level error and denial events to gRPC statuses.
pub(crate) fn map_frontend_error_event(event: FrontendEvent) -> Result<FrontendEvent, Box<Status>> {
    match event {
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            Err(Box::new(Status::failed_precondition(message)))
        }
        FrontendEvent::WorkerTierDenied { denial } => Err(Box::new(Status::permission_denied(format!(
            "denied ({:?}): {}",
            denial.reason, denial.message
        )))),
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
