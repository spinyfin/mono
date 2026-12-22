//! Driver allocation, credentials, exhaustion, pacing, lookup, and quota.

pub(crate) mod agy_credits;
pub(crate) mod driver_allocation;
pub(crate) mod driver_cli_admission;
pub(crate) mod driver_credentials;
pub(crate) mod driver_dispatch;
pub(crate) mod driver_exhaustion;
pub(crate) mod driver_lookup;
pub(crate) mod driver_pacing;
pub(crate) mod driver_quota_failures;
pub(crate) mod driver_quota_history;
pub(crate) mod execution_slices;
pub(crate) mod fleet_inputs;

pub use agy_credits::AGY_CREDIT_FRESHNESS_SECS;
pub use driver_allocation::*;
pub use driver_credentials::*;
pub use driver_exhaustion::*;
pub use driver_pacing::{DRIVER_SHORT_WINDOW_PACING_FLAG, DriverPacingSlotWait};
pub use driver_quota_history::{DRIVER_QUOTA_RETENTION_DAYS, DRIVER_QUOTA_SAMPLE_INTERVAL};
pub use fleet_inputs::{FLEET_DRIVERS, RouterFleetFinished, RouterFleetInputs, RouterFleetLive, RouterFleetQueued};

#[cfg(test)]
mod driver_credentials_tests;
#[cfg(test)]
pub(crate) mod driver_exhaustion_tests;
