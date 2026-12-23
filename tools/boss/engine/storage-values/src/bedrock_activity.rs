//! Sample the Bedrock throttle monitor hands to the concurrency limiter.

/// Activity and storm sample fed from `BedrockThrottleMonitor` into Bedrock's
/// adaptive concurrency state machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct BedrockActivitySample {
    /// Executing Bedrock workers active during this sample. Step-up progress
    /// accrues only when `active_occupancy == limit`.
    #[builder(default)]
    pub active_occupancy: u32,
    /// Active execution milliseconds credited during this sample: time with a
    /// prompt in flight, including waits on local commands and retries.
    #[builder(default)]
    pub active_ms: u64,
    /// Admitted (HTTP 2xx) Bedrock responses observed during this sample.
    #[builder(default)]
    pub admitted_requests: u64,
    /// HTTP 429 throttled attempts observed during this sample.
    #[builder(default)]
    pub throttled_attempts: u64,
    /// True while a throttling storm is active (blocks/resets step-up probing).
    #[builder(default)]
    pub storm_active: bool,
    /// Set once when a new throttling storm episode opens.
    pub storm_evidence: Option<String>,
    /// Epoch milliseconds up to which responses have been counted, this sample
    /// included. Persisted so the next engine resumes from here.
    pub counted_through_ms: Option<i64>,
}
