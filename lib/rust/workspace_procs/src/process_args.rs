//! Process arguments without launching `ps`. Darwin uses sysctl because macOS
//! refuses to execute the setuid `ps` inside a Seatbelt sandbox; Linux uses procfs.

#[cfg(target_os = "macos")]
use std::ffi::c_int;

#[cfg(target_os = "macos")]
fn read_sysctl(name: &mut [c_int], buffer: &mut [u8]) -> Option<usize> {
    let mut len = buffer.len();
    // SAFETY: Both slices are valid for their supplied lengths, len is a
    // writable size_t, and the null newp requests a read-only operation.
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len().try_into().ok()?,
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && len <= buffer.len()).then_some(len)
}

#[cfg(target_os = "macos")]
pub fn arguments(pid: u32) -> Option<Vec<String>> {
    read_procargs2(pid, parse_arguments)
}

/// Read one named environment variable of `pid`, without retaining or logging
/// any other environment entry. Returns `None` when the OS hides the process's
/// environment (another user's process, an Apple platform binary, or an exited
/// pid) or when `key` is unset.
#[cfg(target_os = "macos")]
pub fn environment_value(pid: u32, key: &str) -> Option<String> {
    if key.is_empty() || key.contains('=') {
        return None;
    }
    read_procargs2(pid, |buffer| parse_environment_value(buffer, key))
}

#[cfg(target_os = "macos")]
fn read_procargs2<T>(pid: u32, parse: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
    // `kern.argmax` is fixed for the life of the boot; read it once rather
    // than once per process of an enumeration.
    static ARGMAX: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let capacity = (*ARGMAX.get_or_init(|| {
        let mut size = [0; size_of::<c_int>()];
        read_sysctl(&mut [libc::CTL_KERN, libc::KERN_ARGMAX], &mut size)?;
        usize::try_from(c_int::from_ne_bytes(size)).ok()
    }))?;
    with_argument_buffer(capacity, |buffer| {
        let len = read_sysctl(
            &mut [libc::CTL_KERN, libc::KERN_PROCARGS2, pid.try_into().ok()?],
            buffer,
        )?;
        parse(&buffer[..len])
    })
}

// sysctl overwrites the returned prefix; keep one allocation per reader thread.
#[cfg(any(target_os = "macos", test))]
fn with_argument_buffer<T>(capacity: usize, read: impl FnOnce(&mut [u8]) -> T) -> T {
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    BUFFER.with_borrow_mut(|buffer| {
        if buffer.len() < capacity {
            buffer.resize(capacity, 0);
        }
        read(buffer)
    })
}

#[cfg(test)]
#[test]
fn argument_reads_reuse_the_allocation() {
    let first = with_argument_buffer(1024, |buffer| {
        buffer[0] = 42;
        buffer.as_ptr() as usize
    });
    let second = with_argument_buffer(1024, |buffer| {
        assert_eq!(buffer[0], 42, "the existing buffer must survive between reads");
        buffer.as_ptr() as usize
    });
    assert_eq!(first, second);
    assert_eq!(with_argument_buffer(16, |buffer| buffer.as_ptr() as usize), first);
}

#[cfg(target_os = "macos")]
fn parse_arguments(buffer: &[u8]) -> Option<Vec<String>> {
    let (argc, rest) = buffer.split_at_checked(size_of::<c_int>())?;
    let argc = usize::try_from(c_int::from_ne_bytes(argc.try_into().ok()?)).ok()?;
    if argc == 0 {
        return None;
    }
    // The executable path precedes NUL padding and argc NUL-terminated
    // arguments; environment strings follow and must not affect recognition.
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    let rest = &rest[path_end..];
    let args_start = rest.iter().position(|byte| *byte != 0)?;
    let mut args = rest[args_start..].split_inclusive(|byte| *byte == 0);
    let mut command = Vec::new();
    for _ in 0..argc {
        let arg = args.next()?.strip_suffix(&[0])?;
        command.push(String::from_utf8_lossy(arg).into_owned());
    }
    Some(command)
}

#[cfg(target_os = "macos")]
fn parse_environment_value(buffer: &[u8], key: &str) -> Option<String> {
    let (argc, rest) = buffer.split_at_checked(size_of::<c_int>())?;
    let argc = usize::try_from(c_int::from_ne_bytes(argc.try_into().ok()?)).ok()?;
    if argc == 0 {
        return None;
    }
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    let rest = &rest[path_end..];
    let args_start = rest.iter().position(|byte| *byte != 0)?;
    let mut entries = rest[args_start..].split(|byte| *byte == 0);
    for _ in 0..argc {
        entries.next()?;
    }
    let prefix = format!("{key}=");
    for entry in entries {
        if entry.is_empty() {
            continue;
        }
        if let Some(value) = entry.strip_prefix(prefix.as_bytes()) {
            return Some(String::from_utf8_lossy(value).into_owned());
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub fn arguments(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let command = bytes
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect::<Vec<_>>();
    (!command.is_empty()).then_some(command)
}

#[cfg(target_os = "linux")]
pub fn environment_value(pid: u32, key: &str) -> Option<String> {
    if key.is_empty() || key.contains('=') {
        return None;
    }
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    bytes
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
        .map(|value| String::from_utf8_lossy(value).into_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn arguments(_pid: u32) -> Option<Vec<String>> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn environment_value(_pid: u32, _key: &str) -> Option<String> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn command_excludes_environment_and_preserves_arguments() {
        let mut buffer = 3_i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(b"/bin/sh\0\0\0/bin/sh\0-c\0BOSS_RUN_ID=in_argv\0ENV=ignored\0BOSS_RUN_ID=exec_42\0");
        assert_eq!(
            parse_arguments(&buffer).unwrap(),
            vec!["/bin/sh", "-c", "BOSS_RUN_ID=in_argv"]
        );
        assert_eq!(
            parse_environment_value(&buffer, "BOSS_RUN_ID").as_deref(),
            Some("exec_42"),
            "must read environment entries after argc, never argv strings"
        );
        assert_eq!(parse_environment_value(&buffer, "MISSING"), None);
        buffer.truncate(8);
        assert!(parse_arguments(&buffer).is_none());
        assert!(parse_arguments(&[]).is_none());
    }
}

/// Joined arguments for command recognition and display.
pub fn command(pid: u32) -> Option<String> {
    arguments(pid).map(|args| args.join(" "))
}
