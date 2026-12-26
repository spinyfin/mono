use std::collections::HashSet;

use crate::coordinator_tmux::CoordinatorInstanceId;
use crate::work::WorkDb;

/// Tmux session names of every coordinator instance the engine currently
/// owns: the main coordinator plus each per-device instance with durable
/// metadata whose device is still actively paired. Names come from
/// [`CoordinatorInstanceId`], the single definition of a coordinator
/// session's identity.
///
/// A device instance whose paired client is missing or revoked is left out
/// even when its metadata remains (a teardown that failed or was interrupted
/// leaves the record behind), so the sweep still retires its session. A
/// pairing lookup error is propagated so the caller skips the pass.
pub(super) fn coordinator_session_names(work_db: &WorkDb) -> anyhow::Result<HashSet<String>> {
    let mut names = HashSet::from([CoordinatorInstanceId::Main.session_name()]);
    for raw in work_db.list_coordinator_instance_ids()? {
        match CoordinatorInstanceId::parse(&raw) {
            Ok(instance) => {
                if let CoordinatorInstanceId::Device(device_id) = &instance {
                    match work_db.get_paired_client(device_id)? {
                        Some(client) if client.revoked_at.is_none() => {}
                        _ => continue,
                    }
                }
                names.insert(instance.session_name());
            }
            Err(err) => {
                tracing::warn!(
                    instance_id = %raw,
                    error = %format!("{err:#}"),
                    "tmux session sweep: unparseable coordinator instance id",
                );
            }
        }
    }
    Ok(names)
}
