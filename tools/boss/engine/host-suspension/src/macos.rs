//! macOS host clock adapter using paired unslewed monotonic counters.
//!
//! Pairs `CLOCK_MONOTONIC_RAW` (advances during system sleep; backed by
//! `mach_continuous_time`) with `CLOCK_UPTIME_RAW` (pauses during system sleep;
//! backed by `mach_absolute_time`), anchored to `CLOCK_REALTIME` (Unix epoch
//! milliseconds) and tagged with `kern.bootsessionuuid` (unique per OS boot).
//!
//! Both monotonic counters are raw (unslewed by NTP frequency adjustments) and
//! share the same hardware timebase, avoiding NTP slew drift between the pair
//! during awake intervals.

use std::ffi::CStr;

use crate::posix::{ClockSpec, read_bracketed_clocks};
use crate::{ClockError, ClockPairKind, ClockUnits, HostClock, HostClockSample, HostIdentity};

const MACOS_CLOCK_SPEC: ClockSpec = ClockSpec {
    continuous_id: libc::CLOCK_MONOTONIC_RAW,
    continuous_name: "CLOCK_MONOTONIC_RAW",
    awake_id: libc::CLOCK_UPTIME_RAW,
    awake_name: "CLOCK_UPTIME_RAW",
};

/// Production macOS implementation of [`HostClock`].
#[derive(Debug, Clone)]
pub struct MacosHostClock {
    host_id: String,
    boot_id: Result<String, String>,
    machine_id: Option<String>,
}

impl MacosHostClock {
    /// Construct a macOS host clock bound to the logical `host_id` (typically
    /// [`crate::LOCAL_HOST_ID`]).
    ///
    /// Boot and machine identities are queried once via `sysctlbyname(3)` — a
    /// running process cannot survive an OS reboot, and caching avoids
    /// repeating string sysctls on every sampling tick.
    pub fn new(host_id: impl Into<String>) -> Self {
        let boot_id = read_sysctl_string(c"kern.bootsessionuuid").and_then(|value| {
            if value.is_empty() {
                Err("kern.bootsessionuuid returned an empty value".to_owned())
            } else {
                Ok(value)
            }
        });
        let machine_id = read_host_uuid();
        Self {
            host_id: host_id.into(),
            boot_id,
            machine_id,
        }
    }
}

impl HostClock for MacosHostClock {
    fn sample(&self) -> Result<HostClockSample, ClockError> {
        let boot_id = self
            .boot_id
            .as_ref()
            .map_err(|detail| ClockError::BootIdentityUnavailable { detail: detail.clone() })?
            .clone();

        let reading = read_bracketed_clocks(MACOS_CLOCK_SPEC)?;
        Ok(HostClockSample::builder()
            .identity(HostIdentity {
                host_id: self.host_id.clone(),
                machine_id: self.machine_id.clone(),
                boot_id,
            })
            .clock_pair(ClockPairKind::MacosRawPair)
            .units(ClockUnits::Nanoseconds)
            .wall_unix_ms(reading.wall_unix_ms)
            .continuous_ns(reading.continuous_ns)
            .awake_ns(reading.awake_ns)
            .read_uncertainty_ns(reading.read_uncertainty_ns)
            .build())
    }
}

fn read_sysctl_string(name: &CStr) -> Result<String, String> {
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: `name` is NUL-terminated and `buf` is valid for writes of `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(format!(
            "sysctlbyname({}) failed: {}",
            name.to_string_lossy(),
            std::io::Error::last_os_error()
        ));
    }
    let slice = &buf[..len.min(buf.len())];
    let text = std::str::from_utf8(slice).map_err(|err| {
        format!(
            "sysctlbyname({}) returned non-UTF-8 bytes: {err}",
            name.to_string_lossy()
        )
    })?;
    Ok(text.trim_end_matches('\0').trim().to_owned())
}

/// Best-effort physical machine identifier via Darwin's `gethostuuid(2)` with
/// a zero-wait timeout (never blocks if `configd` is unavailable or sandboxed).
fn read_host_uuid() -> Option<String> {
    unsafe extern "C" {
        fn gethostuuid(id: *mut u8, wait: *const libc::timespec) -> libc::c_int;
    }
    let mut uuid = [0u8; 16];
    let wait = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `uuid` is 16 writable bytes and `wait` is a valid initialized timespec.
    let rc = unsafe { gethostuuid(uuid.as_mut_ptr(), &wait) };
    if rc != 0 || uuid == [0u8; 16] {
        return None;
    }
    Some(format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        uuid[0],
        uuid[1],
        uuid[2],
        uuid[3],
        uuid[4],
        uuid[5],
        uuid[6],
        uuid[7],
        uuid[8],
        uuid[9],
        uuid[10],
        uuid[11],
        uuid[12],
        uuid[13],
        uuid[14],
        uuid[15],
    ))
}
