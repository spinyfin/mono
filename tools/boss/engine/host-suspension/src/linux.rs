//! Linux host clock adapter using `CLOCK_BOOTTIME` and `CLOCK_MONOTONIC`.
//!
//! On Linux, `CLOCK_BOOTTIME` advances across system suspend while
//! `CLOCK_MONOTONIC` pauses during suspend; both share NTP frequency slewing,
//! so their difference tracks suspended time since boot. Boot identity comes
//! from `/proc/sys/kernel/random/boot_id`.

use crate::posix::{ClockSpec, read_bracketed_clocks};
use crate::{ClockError, ClockPairKind, ClockUnits, HostClock, HostClockSample, HostIdentity};

const LINUX_CLOCK_SPEC: ClockSpec = ClockSpec {
    continuous_id: libc::CLOCK_BOOTTIME,
    continuous_name: "CLOCK_BOOTTIME",
    awake_id: libc::CLOCK_MONOTONIC,
    awake_name: "CLOCK_MONOTONIC",
};

/// Production Linux implementation of [`HostClock`].
#[derive(Debug, Clone)]
pub struct LinuxHostClock {
    host_id: String,
    boot_id: Result<String, String>,
    machine_id: Option<String>,
}

impl LinuxHostClock {
    /// Construct a Linux host clock bound to the logical `host_id` (typically
    /// [`crate::LOCAL_HOST_ID`]).
    pub fn new(host_id: impl Into<String>) -> Self {
        let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|raw| raw.trim().to_owned())
            .map_err(|err| format!("reading /proc/sys/kernel/random/boot_id failed: {err}"))
            .and_then(|value| {
                if value.is_empty() {
                    Err("/proc/sys/kernel/random/boot_id was empty".to_owned())
                } else {
                    Ok(value)
                }
            });
        let machine_id = std::fs::read_to_string("/etc/machine-id")
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|value| !value.is_empty());
        Self {
            host_id: host_id.into(),
            boot_id,
            machine_id,
        }
    }
}

impl HostClock for LinuxHostClock {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        let boot_id = self
            .boot_id
            .as_ref()
            .map_err(|detail| ClockError::BootIdentityUnavailable { detail: detail.clone() })?
            .clone();

        let reading = read_bracketed_clocks(LINUX_CLOCK_SPEC)?;
        Ok(HostClockSample::builder()
            .identity(HostIdentity {
                host_id: self.host_id.clone(),
                machine_id: self.machine_id.clone(),
                boot_id,
            })
            .clock_pair(ClockPairKind::LinuxBoottimePair)
            .units(ClockUnits::Nanoseconds)
            .wall_unix_ms(reading.wall_unix_ms)
            .continuous_ns(reading.continuous_ns)
            .awake_ns(reading.awake_ns)
            .read_uncertainty_ns(reading.read_uncertainty_ns)
            .build())
    }
}
