//! Serde default helpers for [`super::FrontendRequest`] fields.

pub(super) fn default_pool_size() -> i64 {
    1
}

/// Serde default for [`super::FrontendRequest::ProbeRun`]'s `interrupt` field.
///
/// `true`, so a payload written before the field existed gets the
/// interrupting behaviour rather than the old wait-for-a-boundary one. That
/// direction is deliberate: the boundary-only path is the one that silently
/// lost probes, so an unspecified request must not opt into it by accident.
pub(super) fn default_probe_interrupt() -> bool {
    true
}
