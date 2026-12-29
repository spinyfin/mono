//! Trigger SQL and detail text for automatic merge decisions and merge-intent
//! origin.

pub(crate) const HEAD_MOVE_DETAIL: &str =
    "Automatic merge ended: the PR head changed. The new head must qualify again.";
pub(crate) const ACTIVE_STATUSES_SQL: &str = "'proposed', 'accepted', 'armed'";
#[cfg(test)]
pub(crate) const REVISION_DETAIL: &str = "Automatic merge ended: a revision started. The new head must qualify again.";
#[cfg(test)]
pub(crate) const WRITER_DETAIL: &str =
    "Automatic merge ended: a branch-writing execution changed. The new head must qualify again.";
