//! Shared POSIX `clock_gettime(2)` bracketed clock reader for Unix platforms.
//!
//! Platform modules ([`crate::macos`], [`crate::linux`]) supply only the
//! continuous/awake [`ClockSpec`] pair and platform-specific boot/machine
//! identity acquisition.

use crate::ClockError;

/// Retry reading the clock bracket if preemption or a mid-read sleep stretches
/// the `c0 -> awake -> wall -> c1` span beyond 1 ms.
const TARGET_READ_SPAN_NS: u64 = 1_000_000;
const MAX_READ_ATTEMPTS: usize = 3;

/// Platform-specific continuous/awake POSIX clock pair.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ClockSpec {
    pub continuous_id: libc::clockid_t,
    pub continuous_name: &'static str,
    pub awake_id: libc::clockid_t,
    pub awake_name: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BracketedReading {
    pub wall_unix_ms: i64,
    pub continuous_ns: u64,
    pub awake_ns: u64,
    pub read_uncertainty_ns: u64,
}

pub(crate) fn read_bracketed_clocks(spec: ClockSpec) -> Result<BracketedReading, ClockError> {
    let mut best: Option<BracketedReading> = None;
    for _ in 0..MAX_READ_ATTEMPTS {
        let c0 = read_clock_ns(spec.continuous_id, spec.continuous_name)?;
        let awake_ns = read_clock_ns(spec.awake_id, spec.awake_name)?;
        let wall_unix_ms = read_realtime_ms()?;
        let c1 = read_clock_ns(spec.continuous_id, spec.continuous_name)?;

        if c1 < c0 {
            return Err(ClockError::NonMonotonicRead {
                clock: spec.continuous_name,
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
