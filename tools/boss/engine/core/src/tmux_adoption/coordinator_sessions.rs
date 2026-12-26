use std::collections::HashSet;

use crate::coordinator_tmux::CoordinatorInstanceId;
use crate::work::WorkDb;

/// Tmux session names of every coordinator instance the engine currently
/// owns: the main coordinator plus each per-device instance with durable
/// metadata. Names come from [`CoordinatorInstanceId`], the single definition
/// of a coordinator session's identity.
pub(super) fn coordinator_session_names(work_db: &WorkDb) -> anyhow::Result<HashSet<String>> {
    let mut names = HashSet::from([CoordinatorInstanceId::Main.session_name()]);
    for raw in work_db.list_coordinator_instance_ids()? {
        match CoordinatorInstanceId::parse(&raw) {
            Ok(instance) => {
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
