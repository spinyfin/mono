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
        Some(provisioner.provision(&id, &ssh_target)),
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
    match boss_client_operator::host_lifecycle::set_host_enabled(&work_db, &id, enabled) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostUpdated { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.message());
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
    match boss_client_operator::host_lifecycle::remove_host(&work_db, &id) {
        Ok(()) => {
            send_response(&sink, &request_id, FrontendEvent::HostRemoved { id });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.message());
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
    match boss_client_operator::host_lifecycle::add_host_tag(&work_db, &host_id, &tag) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostUpdated { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.message());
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
    match boss_client_operator::host_lifecycle::remove_host_tag(&work_db, &host_id, &tag) {
        Ok(host) => {
            send_response(&sink, &request_id, FrontendEvent::HostUpdated { host });
        }
        Err(err) => {
            send_error_msg(&sink, &request_id, err.message());
        }
    }
}

// ── Registration-time provisioning (shared with `bossctl hosts add`) ─────────

/// The remote half of host registration. `handle_add_host` inserts the
/// row, asks this to make the host actually usable, then records the
/// outcome via [`boss_client_operator::host_lifecycle::apply_provision_outcome`].
#[async_trait::async_trait]
pub trait HostProvisioner: Send + Sync {
    async fn provision(&self, host_id: &str, ssh_target: &str) -> boss_protocol::WrapperPushOutcome;
}

/// Production [`HostProvisioner`]: runs the shared registration sequence
/// in [`boss_engine_runtime::host_provisioning`] — control master, wrapper push, `cube`
/// probe, capability discovery. `bossctl hosts add` drives the same function,
/// so the two registration entry points cannot drift.
pub(super) struct SshHostProvisioner;

#[async_trait::async_trait]
impl HostProvisioner for SshHostProvisioner {
    async fn provision(&self, host_id: &str, ssh_target: &str) -> boss_protocol::WrapperPushOutcome {
        let outcome = boss_engine_runtime::host_provisioning::provision_remote_host(host_id, ssh_target).await;
        if let boss_engine_runtime::host_provisioning::RemoteProvisionOutcome::Skipped { reason } = &outcome {
            tracing::warn!(host_id, %reason, "add_host: provisioning skipped");
        }
        wrapper_outcome_from_remote(outcome)
    }
}

/// Single conversion from [`boss_engine_runtime::host_provisioning::RemoteProvisionOutcome`]
/// to [`boss_protocol::WrapperPushOutcome`], shared by both the gRPC operator
/// runtime and the legacy socket provisioner.
pub(super) fn wrapper_outcome_from_remote(
    outcome: boss_engine_runtime::host_provisioning::RemoteProvisionOutcome,
) -> boss_protocol::WrapperPushOutcome {
    use boss_engine_runtime::host_provisioning::RemoteProvisionOutcome;
    use boss_protocol::WrapperPushOutcome;
    match outcome {
        RemoteProvisionOutcome::Ok { capabilities } => WrapperPushOutcome::Ok {
            version: boss_engine_runtime::remote_wrapper::expected_version(),
            capabilities,
        },
        RemoteProvisionOutcome::Skipped { reason } => WrapperPushOutcome::Skipped { reason },
        RemoteProvisionOutcome::Failed { kind, detail } => WrapperPushOutcome::Failed {
            kind: kind.into(),
            detail,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_runtime::host_provisioning::RemoteProvisionOutcome;
    use boss_protocol::WrapperPushOutcome;

    #[test]
    fn wrapper_outcome_from_remote_preserves_all_fields() {
        assert_eq!(
            wrapper_outcome_from_remote(RemoteProvisionOutcome::Ok {
                capabilities: vec!["os=linux".into()],
            }),
            WrapperPushOutcome::Ok {
                version: boss_engine_runtime::remote_wrapper::expected_version(),
                capabilities: vec!["os=linux".into()],
            }
        );
        assert_eq!(
            wrapper_outcome_from_remote(RemoteProvisionOutcome::Skipped {
                reason: "HOME unset".into(),
            }),
            WrapperPushOutcome::Skipped {
                reason: "HOME unset".into(),
            }
        );
        assert_eq!(
            wrapper_outcome_from_remote(RemoteProvisionOutcome::Failed {
                kind: "connection_lost",
                detail: "ssh refused".into(),
            }),
            WrapperPushOutcome::Failed {
                kind: "connection_lost".into(),
                detail: "ssh refused".into(),
            }
        );
    }
}
