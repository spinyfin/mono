//! Shared host and worker-kind eligibility for opencode workers.

use anyhow::ensure;

use crate::{PermissionInput, WorkerKind};

/// Check whether an opencode worker with `display_name` may launch for the
/// requested worker kind and host locality.
pub fn check_launch_scope(display_name: &str, worker_kind: WorkerKind, is_remote: bool) -> anyhow::Result<()> {
    ensure!(!is_remote, "{display_name} requires a local worker host");
    ensure!(
        worker_kind == WorkerKind::Standard,
        "{display_name} supports standard coding workers only"
    );
    Ok(())
}

pub(super) fn check_permission_input(display_name: &str, input: &PermissionInput) -> anyhow::Result<()> {
    check_launch_scope(display_name, input.worker_kind, input.is_remote)
}
