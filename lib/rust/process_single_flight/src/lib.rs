//! Cross-process single flight for a refresh whose result lands in shared
//! state, such as a `git fetch` into a store that many workspaces share.
//!
//! Callers in independent processes that ask for the same refresh at the same
//! time share one run of it instead of each paying for their own. A caller
//! only reuses a run that *started after it asked*, so a reused result is
//! never older than the one the caller would have produced itself.
//!
//! # Protocol
//!
//! Each key owns a directory holding three files:
//!
//! - `state.json`: two counters. `requested` is the number of callers that
//!   have asked so far; `satisfied` is the highest request number a finished,
//!   successful run is known to cover.
//! - `state.lock`: a short-lived lock around every read-modify-write of
//!   `state.json`. It is never held while the operation runs.
//! - `leader.lock`: held by whichever caller is running the operation.
//!
//! A caller takes a ticket (`requested += 1`). It then loops:
//!
//! 1. If `satisfied >= ticket`, a run that started after it asked has
//!    finished successfully: it returns [`Outcome::Joined`] without running.
//! 2. Otherwise it tries `leader.lock` without blocking. On success it
//!    re-reads the state and becomes the leader: it records
//!    `covers = requested` (every ticket handed out before its run starts),
//!    runs the operation, and on success raises `satisfied` to `covers`.
//! 3. Otherwise someone else is running: it sleeps briefly and loops.
//!
//! A failed run records nothing, so its waiters loop and one of them leads a
//! fresh run: an error is never handed to a caller that did not produce it. A
//! leader that dies has its locks released by the kernel, with the same
//! result. Tickets only grow, so no time-based freshness window is involved:
//! a request is satisfied by a run that started after it, or it runs one.
//!
//! A caller never waits without bound. Its [`WaitPolicy`] caps the wait on
//! other leaders; past the cap it runs the operation itself
//! ([`Outcome::Alone`]). Its deadline, if any, ends the wait with
//! [`Outcome::DeadlineExceeded`]. If the coordination files cannot be used at
//! all, the caller runs the operation itself rather than fail.
//!
//! Locks are `flock`-style advisory locks on separately opened file
//! descriptions, so they exclude threads of one process as well as separate
//! processes.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// First pause between polls of a busy leader. Doubles up to [`MAX_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_millis(10);

/// Longest pause between polls of a busy leader.
const MAX_PAUSE: Duration = Duration::from_millis(200);

/// Initial sleep before retrying a transiently contended metadata lock when
/// publishing a completed run's success.
const PUBLISH_LOCK_FIRST_PAUSE: Duration = Duration::from_millis(1);

/// Maximum sleep between metadata-lock retries during success publication.
const PUBLISH_LOCK_MAX_PAUSE: Duration = Duration::from_millis(5);

/// Total time budget for acquiring `state.lock` to publish a completed run.
/// Bounded so a wedged metadata lock never stalls the leader indefinitely.
const PUBLISH_LOCK_BUDGET: Duration = Duration::from_millis(100);

/// The coordination files for one key under one root directory.
#[derive(Debug, Clone)]
pub struct SingleFlight {
    key: String,
    dir: PathBuf,
}

/// How long a caller is prepared to wait on another caller's run.
#[derive(Debug, Clone, Copy)]
pub struct WaitPolicy {
    /// Longest wait on other leaders before running the operation alone. Set
    /// it above the longest a healthy run can take, so it only fires when a
    /// leader is wedged.
    pub max_wait: Duration,
    /// The caller's own deadline. Waiting past it returns
    /// [`Outcome::DeadlineExceeded`].
    pub deadline: Option<Instant>,
}

/// What happened to one call of [`SingleFlight::run`].
#[derive(Debug)]
pub enum Outcome<T, E> {
    /// This caller ran the operation, for itself and every caller whose
    /// request it covered.
    Led(Result<T, E>),
    /// A run that started after this caller asked finished successfully, so
    /// the operation was not run again. `leader_pid` names the process that
    /// ran it, when known.
    Joined { leader_pid: Option<u32> },
    /// The caller ran the operation without coordination.
    Alone { reason: AloneReason, result: Result<T, E> },
    /// The caller's deadline passed while another caller's run was in flight.
    DeadlineExceeded,
}

/// Why a caller ran the operation without coordination.
#[derive(Debug)]
pub enum AloneReason {
    /// The coordination files could not be created, locked, read or written.
    Unavailable(io::Error),
    /// Another caller's run outlasted [`WaitPolicy::max_wait`].
    WaitCapReached { waited: Duration },
}

impl std::fmt::Display for AloneReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(error) => write!(f, "coordination unavailable: {error}"),
            Self::WaitCapReached { waited } => {
                write!(
                    f,
                    "another caller's run outlasted the {:.1}s wait cap",
                    waited.as_secs_f64()
                )
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// The key, for whoever reads the directory by hand.
    #[serde(default)]
    key: String,
    generation: String,
    requested: u64,
    satisfied: u64,
    /// Process that ran the most recent successful run.
    #[serde(default)]
    satisfied_by: Option<u32>,
}

/// An exclusive lock that is released on drop, including when the file
/// descriptor was duplicated into a child between fork and exec.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

enum Poll {
    Satisfied(Option<u32>),
    Lead {
        _leadership: Held,
        covers: u64,
        generation: String,
    },
    Busy,
}

impl SingleFlight {
    /// Coordination for `key` under `root`. Callers coalesce only when they
    /// pass the same root and the same key. Nothing is created until
    /// [`SingleFlight::run`].
    pub fn new(root: &Path, key: &str) -> Self {
        let digest = Sha256::digest(key.as_bytes());
        let name: String = digest[..8].iter().map(|byte| format!("{byte:02x}")).collect();
        Self {
            key: key.to_owned(),
            dir: root.join(name),
        }
    }

    /// Run `op`, or reuse a run of it by another caller that started after
    /// this call began. See the module documentation for the protocol.
    pub fn run<T, E>(&self, policy: WaitPolicy, op: impl FnOnce() -> Result<T, E>) -> Outcome<T, E> {
        let started = Instant::now();
        let mut ticket = None;
        let mut pause = FIRST_PAUSE;
        loop {
            let now = Instant::now();
            if policy.deadline.is_some_and(|deadline| now >= deadline) {
                return Outcome::DeadlineExceeded;
            }
            let waited = now.duration_since(started);
            if waited >= policy.max_wait {
                return Outcome::Alone {
                    reason: AloneReason::WaitCapReached { waited },
                    result: op(),
                };
            }
            if ticket.is_none() {
                match self.register() {
                    Ok(value) => ticket = Some(value),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        return Outcome::Alone {
                            reason: AloneReason::Unavailable(error),
                            result: op(),
                        };
                    }
                }
            }
            let polled = match &ticket {
                Some(ticket) => self.poll(ticket),
                None => Ok(Poll::Busy),
            };
            match polled {
                Ok(Poll::Satisfied(leader_pid)) => return Outcome::Joined { leader_pid },
                Ok(Poll::Lead {
                    _leadership,
                    covers,
                    generation,
                }) => {
                    let result = op();
                    if result.is_ok() {
                        // If this write fails the waiters it covered simply
                        // run again: an unrecorded success costs work, never
                        // freshness.
                        let _ = self.record_success(covers, &generation);
                    }
                    return Outcome::Led(result);
                }
                Ok(Poll::Busy) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    return Outcome::Alone {
                        reason: AloneReason::Unavailable(error),
                        result: op(),
                    };
                }
            }
            let now = Instant::now();
            if policy.deadline.is_some_and(|deadline| now >= deadline) {
                return Outcome::DeadlineExceeded;
            }
            let waited = now.duration_since(started);
            if waited >= policy.max_wait {
                return Outcome::Alone {
                    reason: AloneReason::WaitCapReached { waited },
                    result: op(),
                };
            }
            let mut nap = pause.min(policy.max_wait - waited);
            if let Some(deadline) = policy.deadline {
                nap = nap.min(deadline.duration_since(now));
            }
            std::thread::sleep(nap);
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }

    /// How many callers have asked for this key so far. For diagnostics and
    /// for tests that must know every caller is queued before proceeding.
    pub fn requested(&self) -> io::Result<u64> {
        let _meta = self.lock_meta()?;
        Ok(self.read_state()?.requested)
    }

    fn register(&self) -> io::Result<(String, u64)> {
        fs::create_dir_all(&self.dir)?;
        let _meta = self.lock_meta()?;
        let mut state = self.read_state()?;
        state.requested += 1;
        state.key.clone_from(&self.key);
        self.write_state(&state)?;
        Ok((state.generation, state.requested))
    }

    fn poll(&self, ticket: &(String, u64)) -> io::Result<Poll> {
        {
            let _meta = self.lock_meta()?;
            let state = self.read_state()?;
            check_generation(&state, &ticket.0)?;
            if state.satisfied >= ticket.1 {
                return Ok(Poll::Satisfied(state.satisfied_by));
            }
        }
        let leader = open_lock_file(&self.dir.join("leader.lock"))?;
        if !FileExt::try_lock_exclusive(&leader)? {
            return Ok(Poll::Busy);
        }
        let leadership = Held(leader);
        // Lock order is always leadership, then state: registration and the
        // check above take the state lock alone and never wait on leadership.
        let _meta = self.lock_meta()?;
        let state = self.read_state()?;
        check_generation(&state, &ticket.0)?;
        if state.satisfied >= ticket.1 {
            // A leader finished between the check above and taking leadership.
            return Ok(Poll::Satisfied(state.satisfied_by));
        }
        Ok(Poll::Lead {
            _leadership: leadership,
            covers: state.requested,
            generation: state.generation,
        })
    }

    fn record_success(&self, covers: u64, generation: &str) -> io::Result<()> {
        let _meta = self.lock_meta_bounded(PUBLISH_LOCK_BUDGET)?;
        let mut state = self.read_state()?;
        check_generation(&state, generation)?;
        if covers > state.satisfied {
            state.satisfied = covers;
            state.satisfied_by = Some(std::process::id());
            self.write_state(&state)?;
        }
        Ok(())
    }

    fn lock_meta_bounded(&self, budget: Duration) -> io::Result<Held> {
        let deadline = Instant::now() + budget;
        let mut pause = PUBLISH_LOCK_FIRST_PAUSE;
        loop {
            match self.lock_meta() {
                Ok(held) => return Ok(held),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(pause.min(deadline.duration_since(now)));
                    pause = (pause * 2).min(PUBLISH_LOCK_MAX_PAUSE);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn lock_meta(&self) -> io::Result<Held> {
        let file = open_lock_file(&self.dir.join("state.lock"))?;
        if !FileExt::try_lock_exclusive(&file)? {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        Ok(Held(file))
    }

    /// Read the state. Call with the state lock held. A missing file is a
    /// fresh generation. Tickets and publications from older generations
    /// are rejected, so recovery can only cause extra work.
    fn read_state(&self) -> io::Result<State> {
        match fs::read(self.dir.join("state.json")) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_else(|_| fresh_state())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(fresh_state()),
            Err(error) => Err(error),
        }
    }

    /// Replace the state atomically. Call with the state lock held, which
    /// also makes the fixed temporary name safe.
    fn write_state(&self, state: &State) -> io::Result<()> {
        let temporary = self.dir.join("state.json.tmp");
        fs::write(&temporary, serde_json::to_vec(state).map_err(io::Error::other)?)?;
        fs::rename(temporary, self.dir.join("state.json"))
    }
}

fn fresh_state() -> State {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    State {
        generation: format!(
            "{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
        ..State::default()
    }
}

fn check_generation(state: &State, generation: &str) -> io::Result<()> {
    if state.generation != generation {
        return Err(io::Error::other("coordination metadata generation changed"));
    }
    Ok(())
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod recovery_tests;
