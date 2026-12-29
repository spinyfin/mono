//! Host-registry RPC handlers (AddHost, GetHost, ListHosts, SetHostEnabled,
//! RemoveHost, AddHostTag, RemoveHostTag). Thin wrappers over `WorkDb`'s
//! host CRUD methods; the add path eagerly provisions the remote host —
//! wrapper push, `cube` probe, capability discovery, all shared verbatim
//! with `bossctl hosts add` via [`boss_engine_runtime::host_provisioning`] — so the
//! engine is the single owner of the host lifecycle. Dispatched from
//! `app.rs`.

use super::*;
use boss_protocol::HostSnapshot;

// ── Helpers ──────────────────────────────────────────────────────────────────

fn fetch_snapshot(work_db: &boss_work_db::WorkDb, id: &str) -> anyhow::Result<HostSnapshot> {
    boss_client_operator::host_lifecycle::require_host(work_db, id)
        .map_err(|error| anyhow::anyhow!("{}", error.message()))
}

fn send_error_msg(sink: &super::SessionSink, request_id: &str, msg: impl Into<String>) {
    send_response(sink, request_id, FrontendEvent::Error { message: msg.into() });
}

// ── Handlers ─────────────────────────────────────────────────────────────────

pub(super) async fn handle_list_hosts(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListHosts = req else {
        unreachable!()
    };
    let result = boss_client_operator::host_lifecycle::list_hosts(&work_db, false);
    match result {
        Ok(hosts) => {
            send_response(&sink, &request_id, FrontendEvent::HostsList { hosts });
        }
        Err(err) => {
            tracing::warn!(?err, "list_hosts failed");
            send_error_msg(&sink, &request_id, err.message());
        }
    }
}

pub(super) async fn handle_get_host(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetHost { id } = req else {
        unreachable!()
    };
    match fetch_snapshot(&work_db, &id) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostResult { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.to_string());
        }
    }
}

pub(super) async fn handle_add_host(ctx: Dispatch, req: FrontendRequest) {
    handle_add_host_with(ctx, req, &SshHostProvisioner).await
}

/// [`handle_add_host`] with the remote-provisioning step injected.
/// Production passes [`SshHostProvisioner`]; tests pass a double so the
/// registration path can be driven without an actual remote host.
pub(super) async fn handle_add_host_with(ctx: Dispatch, req: FrontendRequest, provisioner: &dyn HostProvisioner) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::AddHost {
        id,
        ssh_target,
        pool_size,
        tags,
    } = req
    else {
        unreachable!()
    };

    let result = boss_client_operator::host_lifecycle::add_host(
        &work_db,
        &id,
        &ssh_target,
        pool_size,
        &tags,
        Some(async { to_wrapper_outcome(provisioner.provision(&id, &ssh_target).await) }),
    )
    .await;
    match result {
        Ok((host, _)) => send_response(&sink, &request_id, FrontendEvent::HostResult { host }),
        Err(error) => send_error_msg(&sink, &request_id, error.message()),
    }
}

pub(super) async fn handle_set_host_enabled(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetHostEnabled { id, enabled } = req else {
        unreachable!()
    };
    if let Err(err) = work_db.set_host_enabled(&id, enabled) {
        send_error_msg(&sink, &request_id, err.to_string());
        return;
    }
    match fetch_snapshot(&work_db, &id) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostUpdated { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.to_string());
        }
    }
}

pub(super) async fn handle_remove_host(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RemoveHost { id } = req else {
        unreachable!()
    };
    match work_db.remove_host(&id) {
        Ok(()) => {
            send_response(&sink, &request_id, FrontendEvent::HostRemoved { id });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.to_string());
        }
    }
}

pub(super) async fn handle_add_host_tag(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::AddHostTag { host_id, tag } = req else {
        unreachable!()
    };
    if let Err(err) = work_db.add_user_host_capability(&host_id, &tag) {
        send_error_msg(&sink, &request_id, err.to_string());
        return;
    }
    match fetch_snapshot(&work_db, &host_id) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostUpdated { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.to_string());
        }
    }
}

pub(super) async fn handle_remove_host_tag(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RemoveHostTag { host_id, tag } = req else {
        unreachable!()
    };
    if let Err(err) = work_db.remove_user_host_capability(&host_id, &tag) {
        send_error_msg(&sink, &request_id, err.to_string());
        return;
    }
    match fetch_snapshot(&work_db, &host_id) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostUpdated { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.to_string());
        }
    }
}

// ── Registration-time provisioning (shared with `bossctl hosts add`) ─────────

/// What contacting a freshly-registered host produced. Separating the
/// outcome from the DB writes it drives ([`boss_client_operator::host_lifecycle::apply_provision_outcome`]) keeps
/// the talk-to-a-real-machine half behind [`HostProvisioner`], so the
/// registration policy — "a host we could not provision must not be left
/// enabled" — is exercisable without an actual remote.
#[derive(Clone)]
pub enum ProvisionOutcome {
    /// Wrapper installed, `cube` confirmed invocable, and the host's
    /// capabilities discovered. The vec is what the host reported; an
    /// `Ok` never carries a fabricated or defaulted set.
    Ok { capabilities: Vec<String> },
    /// Provisioning was not attempted at all, so the host's enabled state
    /// and error text are left exactly as registered.
    Skipped,
    /// The host could not be reached or provisioned. The string is the
    /// operator-facing reason stored on `last_error_text`.
    Failed(String),
}

/// The remote half of host registration. `handle_add_host` inserts the
/// row, asks this to make the host actually usable, then records the
/// outcome.
#[async_trait::async_trait]
pub trait HostProvisioner: Send + Sync {
    async fn provision(&self, host_id: &str, ssh_target: &str) -> ProvisionOutcome;
}

/// Production [`HostProvisioner`]: runs the shared registration sequence
/// in [`boss_engine_runtime::host_provisioning`] — control master, wrapper push, `cube`
/// probe, capability discovery — and narrows its outcome to what this
/// handler needs. `bossctl hosts add` drives the same function, so the two
/// registration entry points cannot drift.
pub(super) struct SshHostProvisioner;

#[async_trait::async_trait]
impl HostProvisioner for SshHostProvisioner {
    async fn provision(&self, host_id: &str, ssh_target: &str) -> ProvisionOutcome {
        use boss_engine_runtime::host_provisioning::{RemoteProvisionOutcome, provision_remote_host};

        match provision_remote_host(host_id, ssh_target).await {
            RemoteProvisionOutcome::Ok { capabilities } => ProvisionOutcome::Ok { capabilities },
            RemoteProvisionOutcome::Skipped { reason } => {
                tracing::warn!(host_id, %reason, "add_host: provisioning skipped");
                ProvisionOutcome::Skipped
            }
            RemoteProvisionOutcome::Failed { detail, .. } => ProvisionOutcome::Failed(detail),
        }
    }
}

fn to_wrapper_outcome(outcome: ProvisionOutcome) -> boss_protocol::WrapperPushOutcome {
    use boss_protocol::WrapperPushOutcome;
    match outcome {
        ProvisionOutcome::Skipped => WrapperPushOutcome::Skipped { reason: String::new() },
        ProvisionOutcome::Ok { capabilities } => WrapperPushOutcome::Ok {
            version: boss_engine_runtime::remote_wrapper::expected_version(),
            capabilities,
        },
        ProvisionOutcome::Failed(detail) => WrapperPushOutcome::Failed {
            kind: "unclassified".into(),
            detail,
        },
    }
}
