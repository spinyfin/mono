//! Host snapshots and provisioning state shared with the older socket handlers.

use boss_protocol::{HostCapabilitySnapshot, HostSnapshot, WrapperPushOutcome};
use boss_work_db::WorkDb;
use tonic::Status;

pub fn list_hosts(db: &WorkDb, only_enabled: bool) -> Result<Vec<HostSnapshot>, Box<Status>> {
    db.list_hosts()
        .map_err(host_error)?
        .into_iter()
        .filter(|host| !only_enabled || host.enabled)
        .map(|host| require_host(db, &host.id))
        .collect()
}

/// Both socket APIs use the same registration and result-persistence sequence.
pub async fn add_host(
    db: &WorkDb,
    id: &str,
    target: &str,
    pool_size: i64,
    tags: &[String],
    provisioning: Option<impl std::future::Future<Output = WrapperPushOutcome>>,
) -> Result<(HostSnapshot, Option<WrapperPushOutcome>), Box<Status>> {
    db.add_host(id, target, pool_size, tags).map_err(host_error)?;
    let outcome = if let Some(provisioning) = provisioning {
        let outcome = provisioning.await;
        apply_provision_outcome(db, id, &outcome);
        Some(outcome)
    } else {
        None
    };
    Ok((require_host(db, id)?, outcome))
}

pub fn get_host(db: &WorkDb, id: &str) -> Result<Option<HostSnapshot>, Box<Status>> {
    let Some(host) = db.get_host(id).map_err(host_error)? else {
        return Ok(None);
    };
    let capabilities = db
        .list_host_capabilities(id)
        .map_err(host_error)?
        .into_iter()
        .map(|cap| HostCapabilitySnapshot {
            capability: cap.capability,
            source: cap.source,
        })
        .collect();
    Ok(Some(HostSnapshot {
        id: host.id,
        ssh_target: host.ssh_target,
        pool_size: host.pool_size,
        enabled: host.enabled,
        last_seen_at: host.last_seen_at,
        last_error_text: host.last_error_text,
        consecutive_failures: host.consecutive_failures,
        created_at: host.created_at,
        capabilities,
    }))
}

pub fn require_host(db: &WorkDb, id: &str) -> Result<HostSnapshot, Box<Status>> {
    get_host(db, id)?.ok_or_else(|| Box::new(Status::not_found(format!("host '{id}' not found"))))
}

pub fn host_error(error: anyhow::Error) -> Box<Status> {
    Box::new(Status::failed_precondition(format!("{error:#}")))
}

pub fn set_host_enabled(db: &WorkDb, id: &str, enabled: bool) -> Result<HostSnapshot, Box<Status>> {
    db.set_host_enabled(id, enabled).map_err(host_error)?;
    require_host(db, id)
}

pub fn remove_host(db: &WorkDb, id: &str) -> Result<(), Box<Status>> {
    db.remove_host(id).map_err(host_error)
}

pub fn add_host_tag(db: &WorkDb, host_id: &str, tag: &str) -> Result<HostSnapshot, Box<Status>> {
    db.add_user_host_capability(host_id, tag).map_err(host_error)?;
    require_host(db, host_id)
}

pub fn remove_host_tag(db: &WorkDb, host_id: &str, tag: &str) -> Result<HostSnapshot, Box<Status>> {
    db.remove_user_host_capability(host_id, tag).map_err(host_error)?;
    require_host(db, host_id)
}

pub fn update_host_tags(
    db: &WorkDb,
    host_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<HostSnapshot, Box<Status>> {
    for tag in add {
        db.add_user_host_capability(host_id, tag).map_err(host_error)?;
    }
    for tag in remove {
        db.remove_user_host_capability(host_id, tag).map_err(host_error)?;
    }
    require_host(db, host_id)
}

/// Preserve registration's existing best-effort contact/capability recording.
pub fn apply_provision_outcome(db: &WorkDb, id: &str, outcome: &WrapperPushOutcome) {
    match outcome {
        WrapperPushOutcome::Skipped { .. } => {}
        WrapperPushOutcome::Ok { capabilities, .. } => {
            if let Err(error) = db.record_host_contact_success(id) {
                tracing::warn!(host_id = id, %error, "failed to record successful host contact");
            }
            if let Err(error) = db.replace_auto_host_capabilities(id, capabilities) {
                tracing::warn!(host_id = id, %error, "failed to persist discovered host capabilities");
            }
        }
        WrapperPushOutcome::Failed { detail, .. } => {
            tracing::warn!(host_id = id, %detail, "provisioning failed; disabling host");
            let _ = db.set_host_enabled(id, false);
            let _ = db.set_host_last_error(id, Some(detail));
        }
    }
}
