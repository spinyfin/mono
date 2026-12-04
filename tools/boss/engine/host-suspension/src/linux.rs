//! Linux host clock adapter using `CLOCK_BOOTTIME` and `CLOCK_MONOTONIC`.
//!
//! On Linux, `CLOCK_BOOTTIME` advances across system suspend while
//! `CLOCK_MONOTONIC` pauses during suspend; both share NTP frequency slewing,
//! so their difference tracks suspended time since boot. Boot identity comes
//! from `/proc/sys/kernel/random/boot_id` (matching `tools/boss/engine/spoke`).

use crate::{ClockError, ClockPairKind, ClockUnits, HostClock, HostClockSample, HostIdentity};

const TARGET_READ_SPAN_NS: u64 = 1_000_000;
const MAX_READ_ATTEMPTS: usize = 3;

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

        let reading = read_bracketed_clocks()?;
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

#[derive(Debug, Clone, Copy)]
struct BracketedReading {
    wall_unix_ms: i64,
    continuous_ns: u64,
    awake_ns: u64,
    read_uncertainty_ns: u64,
}

fn read_bracketed_clocks() -> Result<BracketedReading, ClockError> {
    let mut best: Option<BracketedReading> = None;
    for _ in 0..MAX_READ_ATTEMPTS {
        let c0 = read_clock_ns(libc::CLOCK_BOOTTIME, "CLOCK_BOOTTIME")?;
        let awake_ns = read_clock_ns(libc::CLOCK_MONOTONIC, "CLOCK_MONOTONIC")?;
        let wall_unix_ms = read_realtime_ms()?;
        let c1 = read_clock_ns(libc::CLOCK_BOOTTIME, "CLOCK_BOOTTIME")?;

        if c1 < c0 {
            return Err(ClockError::NonMonotonicRead {
                clock: "CLOCK_BOOTTIME",
                before_ns: c0,
                after_ns: c1,
            });
        }
        let span = c1 - c0;
        let candidate = BracketedReading {
            wall_unix_ms,
            continuous_ns: c0 + span / 2,
            awake_ns,
            read_uncertainty_ns: span,
        };
        if best.is_none_or(|prev| candidate.read_uncertainty_ns < prev.read_uncertainty_ns) {
            best = Some(candidate);
        }
        if span <= TARGET_READ_SPAN_NS {
            break;
        }
    }
    Ok(best.expect("MAX_READ_ATTEMPTS is at least 1"))
}

fn read_clock_ns(clock_id: libc::clockid_t, clock_name: &'static str) -> Result<u64, ClockError> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid writable `libc::timespec`.
    let rc = unsafe { libc::clock_gettime(clock_id, &mut ts) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(ClockError::SyscallFailed {
            call: clock_name,
            errno: err.raw_os_error(),
            detail: err.to_string(),
        });
    }
    timespec_to_u64_ns(clock_name, ts)
}

fn read_realtime_ms() -> Result<i64, ClockError> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid writable `libc::timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(ClockError::SyscallFailed {
            call: "CLOCK_REALTIME",
            errno: err.raw_os_error(),
            detail: err.to_string(),
        });
    }
    if !(0..1_000_000_000).contains(&ts.tv_nsec) {
        return Err(ClockError::InvalidClockValue {
            clock: "CLOCK_REALTIME",
            detail: format!("tv_nsec out of range: {}", ts.tv_nsec),
        });
    }
    let sec_ms = ts
        .tv_sec
        .checked_mul(1_000)
        .ok_or_else(|| ClockError::InvalidClockValue {
            clock: "CLOCK_REALTIME",
            detail: format!("tv_sec overflowed milliseconds: {}", ts.tv_sec),
        })?;
    let nsec_ms = ts.tv_nsec / 1_000_000;
    sec_ms
        .checked_add(nsec_ms)
        .ok_or_else(|| ClockError::InvalidClockValue {
            clock: "CLOCK_REALTIME",
            detail: "realtime epoch milliseconds overflowed i64".to_owned(),
        })
}

fn timespec_to_u64_ns(clock_name: &'static str, ts: libc::timespec) -> Result<u64, ClockError> {
    if ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
        return Err(ClockError::InvalidClockValue {
            clock: clock_name,
            detail: format!("invalid timespec: sec={}, nsec={}", ts.tv_sec, ts.tv_nsec),
        });
    }
    let sec_ns = (ts.tv_sec as u64)
        .checked_mul(1_000_000_000)
        .ok_or_else(|| ClockError::InvalidClockValue {
            clock: clock_name,
            detail: format!("tv_sec overflowed u64 nanoseconds: {}", ts.tv_sec),
        })?;
    sec_ns
        .checked_add(ts.tv_nsec as u64)
        .ok_or_else(|| ClockError::InvalidClockValue {
            clock: clock_name,
            detail: "nanoseconds overflowed u64".to_owned(),
        })
}
