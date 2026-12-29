//! Bounded synchronous process execution shared by command-line tools.
use std::io::Read;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a timed-out child has after SIGTERM before the group is SIGKILL'd
/// when a caller opts in. git removes lockfiles from SIGTERM handlers, not
/// SIGKILL. Existing callers default to immediate SIGKILL.
pub const TERM_GRACE: Duration = Duration::from_secs(5);

/// How many times [`retry_on_etxtbsy`] runs the operation before giving up.
#[cfg(unix)]
const ETXTBSY_SPAWN_ATTEMPTS: u32 = 50;
#[cfg(unix)]
const ETXTBSY_SPAWN_RETRY_SLEEP: Duration = Duration::from_millis(20);

/// Run `spawn`, retrying briefly while it fails with `ETXTBSY`.
///
/// Linux fails `execve` with `ETXTBSY` while any fd still has the executable
/// open for write, including a write fd briefly inherited by a child forked on
/// another thread. The writer closes shortly, so retry the spawn. A failed
/// spawn has no side effects, so `spawn` is safe to call repeatedly. Any other
/// result, and `ETXTBSY` after the last attempt, is returned unchanged.
pub fn retry_on_etxtbsy<T>(mut spawn: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(unix)]
    {
        for _ in 1..ETXTBSY_SPAWN_ATTEMPTS {
            match spawn() {
                Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(ETXTBSY_SPAWN_RETRY_SLEEP),
                result => return result,
            }
        }
    }
    spawn()
}

/// Retry an operation up to 50 times, 20 ms apart, if it fails with `ETXTBSY`.
/// Other errors and successful results are returned immediately.
pub fn retry_text_file_busy<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    // A freshly written executable can be briefly "text file busy" when another
    // thread forked while its write descriptor was still open; that clears as
    // soon as the forked child execs, so retry for a short bounded time.
    let mut attempts = 0;
    loop {
        match operation() {
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}
/// Run a prepared command, capturing its output, and kill it if it does not
/// exit before `timeout`.
///
/// Reader threads keep a command that writes heavily to both pipes from
/// deadlocking. On timeout their output is intentionally discarded: child
/// processes can inherit the pipe descriptors, so joining the readers after
/// killing only the direct child could wait indefinitely for those descendants.
pub fn output_blocking_timeout(command: &mut Command, timeout: Duration) -> std::io::Result<Output> {
    output_bounded(command, timeout, false, |_| {}, |_| {})
}

/// Like [`output_blocking_timeout`], but the child leads its own process group
/// and a timeout kills the whole group, so descendants the child spawned (a
/// `git ls-remote` under `cube workspace status`, say) die with it instead of
/// being orphaned and left holding the output pipes.
///
/// `on_spawn` receives the child's pid (which is also its process-group id) as
/// soon as it exists, so a caller can track the subprocess while it runs and
/// reap it with [`kill_process_group`] if it needs to be abandoned early.
///
/// The deadline also covers draining the output: a child that exits while a
/// descendant still holds its pipe open is treated as timed out rather than
/// waited on indefinitely.
#[cfg(unix)]
pub fn output_blocking_timeout_in_group(
    command: &mut Command,
    timeout: Duration,
    on_spawn: impl FnOnce(u32),
) -> std::io::Result<Output> {
    output_bounded(command, timeout, true, on_spawn, |_| {})
}

struct Lifecycle {
    timeout: Duration,
    stall: Option<Duration>,
    term_grace: Option<Duration>,
    kill_group: bool,
}

/// Like [`output_blocking_timeout_in_group`], plus optional stall and SIGTERM grace.
///
/// `stall` is inactivity on stdout/stderr: a child that produces no output for
/// that long is killed even if the overall timeout has not expired. `None`
/// disables stall detection.
///
/// `term_grace` is how long to wait after SIGTERM before SIGKILL. `None`
/// SIGKILL's immediately, matching [`output_blocking_timeout_in_group`].
#[cfg(unix)]
pub fn output_blocking_timeout_in_group_with_stall(
    command: &mut Command,
    timeout: Duration,
    stall: Option<Duration>,
    term_grace: Option<Duration>,
    on_spawn: impl FnOnce(u32),
) -> std::io::Result<Output> {
    output_with_lifecycle(
        command,
        Lifecycle {
            timeout,
            stall,
            term_grace,
            kill_group: true,
        },
        on_spawn,
        |_| {},
        || {},
        None,
        None,
    )
}

/// Like the group runner, but invalidates cancellation handles before any reap.
#[cfg(unix)]
pub fn output_blocking_timeout_in_group_with_lifecycle(
    command: &mut Command,
    timeout: Duration,
    on_spawn: impl FnOnce(u32),
    before_reap: impl FnOnce(),
) -> std::io::Result<Output> {
    output_with_lifecycle(
        command,
        Lifecycle {
            timeout,
            stall: None,
            term_grace: None,
            kill_group: true,
        },
        on_spawn,
        |_| {},
        before_reap,
        None,
        None,
    )
}

/// Like [`output_blocking_timeout_in_group_with_lifecycle`], mirroring stdout
/// bytes into `partial_stdout` as they are read so callers can still inspect
/// output emitted before a timeout or cancellation, plus an optional external
/// flag that expires the runner's own deadline through the same group-kill and
/// `TimedOut` return path.
#[cfg(unix)]
pub fn output_blocking_timeout_in_group_with_partial_stdout_and_expire(
    command: &mut Command,
    timeout: Duration,
    partial_stdout: Arc<Mutex<Vec<u8>>>,
    expire: Option<Arc<AtomicBool>>,
    on_spawn: impl FnOnce(u32),
    before_reap: impl FnOnce(),
) -> std::io::Result<Output> {
    output_with_lifecycle(
        command,
        Lifecycle {
            timeout,
            stall: None,
            term_grace: None,
            kill_group: true,
        },
        on_spawn,
        |_| {},
        before_reap,
        Some(partial_stdout),
        expire,
    )
}

/// Run a command that writes straight to this process's stdout and stderr, so
/// its output appears as it is produced and is still there after a timeout.
/// Stdin is closed. On Unix the child leads its own process group and a timeout
/// kills the whole group, waiting `term_grace` after SIGTERM when it is set.
pub fn status_blocking_timeout_in_group(
    command: &mut Command,
    timeout: Duration,
    term_grace: Option<Duration>,
) -> std::io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = retry_on_etxtbsy(|| command.spawn())?;
    let deadline = Instant::now() + timeout;
    let mut poll_delay = Duration::from_millis(1);
    loop {
        match exited_without_reaping(&mut child) {
            Ok(true) => return child.wait(),
            Ok(false) if Instant::now() < deadline => {
                std::thread::sleep(poll_delay.min(deadline.saturating_duration_since(Instant::now())));
                poll_delay = (poll_delay * 2).min(Duration::from_millis(20));
            }
            Ok(false) => {
                reap_with_term_then_kill(&mut child, true, term_grace);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("{program} exceeded {timeout:?} timeout"),
                ));
            }
            Err(err) => {
                reap_with_term_then_kill(&mut child, true, term_grace);
                return Err(err);
            }
        }
    }
}

/// SIGKILL every process in the group led by `pgid`. Best-effort: a group that
/// has already exited is not an error.
#[cfg(unix)]
pub fn kill_process_group(pgid: u32) {
    signal_group(pgid, libc::SIGKILL);
}

#[cfg(unix)]
fn signal_group(pgid: u32, signal: i32) {
    if let Ok(pgid) = i32::try_from(pgid)
        && pgid > 0
    {
        // SAFETY: killpg takes plain integers and has no memory-safety preconditions.
        unsafe {
            libc::killpg(pgid, signal);
        }
    }
}

#[cfg(unix)]
fn signal_pid(pid: u32, signal: i32) {
    if let Ok(pid) = i32::try_from(pid)
        && pid > 0
    {
        // SAFETY: kill takes plain integers and has no memory-safety preconditions.
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

/// Execute with an optional isolated group and a polling callback.
pub fn output_bounded(
    command: &mut Command,
    timeout: Duration,
    kill_group: bool,
    on_spawn: impl FnOnce(u32),
    on_poll: impl FnMut(Duration),
) -> std::io::Result<Output> {
    output_with_lifecycle(
        command,
        Lifecycle {
            timeout,
            stall: None,
            term_grace: None,
            kill_group,
        },
        on_spawn,
        on_poll,
        || {},
        None,
        None,
    )
}

fn output_with_lifecycle(
    command: &mut Command,
    lifecycle: Lifecycle,
    on_spawn: impl FnOnce(u32),
    mut on_poll: impl FnMut(Duration),
    before_reap: impl FnOnce(),
    partial_stdout: Option<Arc<Mutex<Vec<u8>>>>,
    expire: Option<Arc<AtomicBool>>,
) -> std::io::Result<Output> {
    let Lifecycle {
        timeout,
        stall,
        term_grace,
        kill_group,
    } = lifecycle;
    #[cfg(unix)]
    if kill_group {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let program = command.get_program().to_string_lossy().into_owned();
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = retry_on_etxtbsy(|| command.spawn())?;
    let mut before_reap = Some(before_reap);
    on_spawn(child.id());
    let mut kill = |child: &mut std::process::Child| {
        if let Some(callback) = before_reap.take() {
            callback();
        }
        reap_with_term_then_kill(child, kill_group, term_grace);
    };
    let timed_out = |reason: &str| std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{program} {reason}"));
    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let last_progress = Arc::new(Mutex::new(Instant::now()));
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    spawn_reader(stdout, stdout_tx, Arc::clone(&last_progress), partial_stdout);
    spawn_reader(stderr, stderr_tx, Arc::clone(&last_progress), None);
    let started = Instant::now();
    let deadline = started + timeout;
    let mut poll_delay = Duration::from_millis(1);
    let is_expired = || expire.as_deref().is_some_and(|flag| flag.load(Ordering::Acquire));
    loop {
        on_poll(started.elapsed());
        match exited_without_reaping(&mut child) {
            Ok(true) => break,
            Ok(false) if !is_expired() && Instant::now() < deadline => {
                if stalled(last_progress.as_ref(), stall) {
                    kill(&mut child);
                    return Err(timed_out(&stall_reason(stall)));
                }
                std::thread::sleep(poll_delay.min(deadline.saturating_duration_since(Instant::now())));
                poll_delay = (poll_delay * 2).min(Duration::from_millis(20));
            }
            Ok(false) => {
                kill(&mut child);
                return Err(timed_out(&format!("exceeded {timeout:?} timeout")));
            }
            Err(err) => {
                kill(&mut child);
                return Err(err);
            }
        }
    }
    let mut drain = |rx: &std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>| {
        loop {
            on_poll(started.elapsed());
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining.min(Duration::from_millis(20))) {
                Ok(result) => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !is_expired() && Instant::now() < deadline => {}
                Err(_) => return Err(timed_out(&format!("exceeded {timeout:?} timeout"))),
            }
        }
    };
    let stdout = drain(&stdout_rx);
    let stderr = drain(&stderr_rx);
    // Keep the child unreaped while draining: its PID still anchors the group.
    if stdout.is_err() || stderr.is_err() {
        kill(&mut child);
    } else if let Some(callback) = before_reap.take() {
        callback();
    }
    let status = child.wait()?;
    match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => Ok(Output { status, stdout, stderr }),
        (stdout, stderr) => Err(stdout.err().or(stderr.err()).expect("one side failed")),
    }
}

fn spawn_reader(
    mut pipe: impl Read + Send + 'static,
    tx: std::sync::mpsc::Sender<std::io::Result<Vec<u8>>>,
    last_progress: Arc<Mutex<Instant>>,
    partial_buf: Option<Arc<Mutex<Vec<u8>>>>,
) {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let result = loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break Ok(buf),
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(ref shared) = partial_buf {
                        shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend_from_slice(&chunk[..n]);
                    }
                    if let Ok(mut guard) = last_progress.lock() {
                        *guard = Instant::now();
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => break Err(err),
            }
        };
        let _ = tx.send(result);
    });
}

fn stalled(last_progress: &Mutex<Instant>, stall: Option<Duration>) -> bool {
    let Some(stall) = stall else {
        return false;
    };
    last_progress
        .lock()
        .map(|last| Instant::now().saturating_duration_since(*last) >= stall)
        .unwrap_or(false)
}

fn stall_reason(stall: Option<Duration>) -> String {
    format!("stalled after {:?} with no output", stall.unwrap_or_default())
}

fn reap_with_term_then_kill(child: &mut std::process::Child, kill_group: bool, term_grace: Option<Duration>) {
    #[cfg(unix)]
    {
        let pid = child.id();
        if let Some(grace) = term_grace {
            if kill_group {
                signal_group(pid, libc::SIGTERM);
            } else {
                signal_pid(pid, libc::SIGTERM);
            }
            let grace_deadline = Instant::now() + grace;
            loop {
                match exited_without_reaping(child) {
                    Ok(true) => break,
                    Ok(false) if Instant::now() < grace_deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => break,
                }
            }
        }
        if kill_group {
            kill_process_group(pid);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
fn exited_without_reaping(child: &mut std::process::Child) -> std::io::Result<bool> {
    child_exited_without_reaping(child.id())
}

/// Whether the direct child `pid` has exited, leaving it unreaped.
///
/// An unreaped child keeps its PID, and so the process group it leads, from
/// being reused. A caller that owns the child through another API (for example
/// `tokio::process::Child`) can therefore learn that it exited and still signal
/// its group safely before reaping it. `pid` must be a child of this process
/// that has not been waited on.
#[cfg(unix)]
pub fn child_exited_without_reaping(pid: u32) -> std::io::Result<bool> {
    // SAFETY: info is writable and waitid only inspects our unreaped child.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { info.si_pid() } != 0)
    }
}

#[cfg(not(unix))]
fn exited_without_reaping(child: &mut std::process::Child) -> std::io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    fn process_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only probes for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    #[test]
    fn exit_check_by_pid_sees_the_exit_and_leaves_the_status_collectable() {
        let mut child = Command::new("/bin/sh").arg("-c").arg("exit 7").spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !child_exited_without_reaping(child.id()).unwrap() {
            assert!(Instant::now() < deadline, "child never reported as exited");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Asking again still answers: the check did not consume the exit.
        assert!(child_exited_without_reaping(child.id()).unwrap());
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }

    #[test]
    fn exit_check_by_pid_reports_a_running_child_as_running() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let running = child_exited_without_reaping(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(!running.unwrap());
    }

    #[test]
    fn inherited_stdio_runner_reports_the_exit_status() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 3"]);
        let status = status_blocking_timeout_in_group(&mut command, Duration::from_secs(30), None).expect("run");
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    fn inherited_stdio_runner_kills_a_child_that_exceeds_the_timeout() {
        let mut command = Command::new("sleep");
        command.arg("60");
        let err =
            status_blocking_timeout_in_group(&mut command, Duration::from_millis(100), None).expect_err("timeout");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn group_timeout_returns_promptly_with_orphaned_sleep_descendant() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("sleep 60 & sleep 60");
        let started = Instant::now();
        let err = output_blocking_timeout_in_group(&mut command, Duration::from_millis(200), |_| {}).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "timeout hung on pipe drain: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn stall_timeout_kills_a_silent_child_before_the_overall_deadline() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let started = Instant::now();
        let err = output_blocking_timeout_in_group_with_stall(
            &mut command,
            Duration::from_secs(30),
            Some(Duration::from_millis(200)),
            None,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(err.to_string().contains("stalled"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "stall waited for the overall timeout: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn silent_child_succeeds_when_stall_is_disabled() {
        let mut command = Command::new("sleep");
        command.arg("0.4");
        let output =
            output_blocking_timeout_in_group_with_stall(&mut command, Duration::from_secs(5), None, None, |_| {})
                .expect("silent sleep must succeed when stall is disabled");
        assert!(output.status.success());
    }

    #[test]
    fn timeout_without_term_grace_sigkills_a_term_ignoring_child_promptly() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("trap '' TERM; sleep 30");
        let started = Instant::now();
        let err =
            output_blocking_timeout_in_group_with_stall(&mut command, Duration::from_millis(200), None, None, |_| {})
                .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "immediate SIGKILL waited on SIGTERM grace: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn timeout_with_term_grace_waits_before_killing_a_term_ignoring_child() {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("trap '' TERM; sleep 30");
        let started = Instant::now();
        let err = output_blocking_timeout_in_group_with_stall(
            &mut command,
            Duration::from_millis(200),
            None,
            Some(Duration::from_millis(400)),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() >= Duration::from_millis(400),
            "SIGTERM grace was skipped: {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "SIGTERM grace hung: {:?}",
            started.elapsed()
        );
    }

    struct ScriptedReader {
        steps: std::collections::VecDeque<std::io::Result<Vec<u8>>>,
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.steps.pop_front() {
                None => Ok(0),
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(err)) => Err(err),
            }
        }
    }

    #[test]
    fn spawn_reader_retries_interrupted_and_propagates_hard_error() {
        let reader = ScriptedReader {
            steps: std::collections::VecDeque::from([
                Ok(b"partial".to_vec()),
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "eintr")),
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe broke")),
            ]),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let last_progress = Arc::new(Mutex::new(Instant::now()));
        spawn_reader(reader, tx, last_progress, None);
        let err = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader must send result")
            .expect_err("hard read error must not return truncated Ok");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe, "{err}");
    }

    #[test]
    fn spawn_reader_retries_interrupted_until_eof() {
        let reader = ScriptedReader {
            steps: std::collections::VecDeque::from([
                Ok(b"hello ".to_vec()),
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "eintr")),
                Ok(b"world".to_vec()),
            ]),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let last_progress = Arc::new(Mutex::new(Instant::now()));
        spawn_reader(reader, tx, last_progress, None);
        let data = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reader must send result")
            .expect("Interrupted must be retried until EOF");
        assert_eq!(data, b"hello world");
    }

    #[test]
    fn group_timeout_kills_grandchildren() {
        let pid_file = std::env::temp_dir().join(format!("process-runner-grandchild-{}", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("sleep 60 & echo $! > {}; wait", pid_file.display()));
        let err = output_blocking_timeout_in_group(&mut command, Duration::from_millis(300), |_| {}).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        let grandchild: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let _ = std::fs::remove_file(&pid_file);
        let deadline = Instant::now() + Duration::from_secs(5);
        while process_alive(grandchild) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !process_alive(grandchild),
            "grandchild {grandchild} survived the timeout"
        );
    }
}
