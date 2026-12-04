//! macOS host clock adapter using paired unslewed monotonic counters.
//!
//! Pairs `CLOCK_MONOTONIC_RAW` (advances during system sleep; backed by
//! `mach_continuous_time`) with `CLOCK_UPTIME_RAW` (pauses during system sleep;
//! backed by `mach_absolute_time`), anchored to `CLOCK_REALTIME` (Unix epoch
//! milliseconds) and tagged with `kern.bootsessionuuid` (unique per OS boot).
//!
//! Both monotonic counters are raw (unslewed by NTP frequency adjustments) and
//! share the same hardware timebase, avoiding NTP slew drift between the pair
//! during awake intervals — matching `tools/boss/engine/spoke/src/main.rs`.

use std::ffi::CStr;

use crate::{ClockError, ClockPairKind, ClockUnits, HostClock, HostClockSample, HostIdentity};

/// Retry reading the clock bracket if preemption or a mid-read sleep stretches
/// the `c0 -> awake -> wall -> c1` span beyond 1 ms.
const TARGET_READ_SPAN_NS: u64 = 1_000_000;
const MAX_READ_ATTEMPTS: usize = 3;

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

        let reading = read_bracketed_clocks()?;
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
        let c0 = read_clock_ns(libc::CLOCK_MONOTONIC_RAW, "CLOCK_MONOTONIC_RAW")?;
        let awake_ns = read_clock_ns(libc::CLOCK_UPTIME_RAW, "CLOCK_UPTIME_RAW")?;
        let wall_unix_ms = read_realtime_ms()?;
        let c1 = read_clock_ns(libc::CLOCK_MONOTONIC_RAW, "CLOCK_MONOTONIC_RAW")?;

        if c1 < c0 {
            return Err(ClockError::NonMonotonicRead {
                clock: "CLOCK_MONOTONIC_RAW",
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
