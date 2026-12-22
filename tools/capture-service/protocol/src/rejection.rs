//! Metadata on busy and quarantine rejections. Both the service and the client
//! must use these names so a rename cannot silently turn a safe retry into an
//! unknown outcome.

/// Host slot state on a `FailedPrecondition` rejection.
pub const SLOT_KEY: &str = "capture-slot";
/// Value of [`SLOT_KEY`] when the host accepted nothing and callers may try
/// another compatible host.
pub const SLOT_QUARANTINED: &str = "quarantined";
/// Standard gRPC retry delay, milliseconds, on busy and quarantine rejections.
pub const PUSHBACK_MS_KEY: &str = "grpc-retry-pushback-ms";
