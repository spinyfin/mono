//! Coalesce equivalent `jj git fetch` runs that overlap across cube
//! processes sharing one store.
//!
//! Every workspace of a repository shares one jj repo and git store, so a
//! fetch from any of them refreshes the remote-tracking refs all of them see.
//! When several cube processes (leases, releases, `workspace goto`, rebases)
//! fetch the same store at once, each run still pays for a full negotiation
//! and a whole-store connectivity check. Here callers asking for the *same*
//! fetch (same store, same command line, same environment) share one run that
//! started after they asked. See `process_single_flight` for the protocol and
//! its guarantees: no reuse of a run that began before the caller asked, no
//! sharing of failures, bounded waits.
//!
//! The coordination files live in `cube-fetch-coalesce/` beside the store's
//! other cube locks. Set `CUBE_FETCH_COALESCING=0` to fetch exactly as before;
//! the Boss engine sets it from its `cube_fetch_coalescing` feature flag.

use std::path::Path;
use std::time::{Duration, Instant};

use process_single_flight::{Outcome, SingleFlight, WaitPolicy};

use crate::app::errors::{CubeError, Result};
use crate::app::jj::network_cmd_total_bound;
use crate::audit;
use crate::command_runner::CommandInvocation;

/// Kill switch. Coalescing is on unless this is `0`, `false`, `off` or `no`.
pub(super) const COALESCING_ENV: &str = "CUBE_FETCH_COALESCING";

/// Directory, inside the shared jj repo dir, holding the coordination files.
const COORDINATION_DIR: &str = "cube-fetch-coalesce";

/// Extra wait on top of the longest a healthy leader's fetch can take
/// (every attempt and retry) before a waiter gives up and fetches itself.
const WAIT_SLACK: Duration = Duration::from_secs(30);

pub(super) fn coalescing_enabled() -> bool {
    enabled_by(std::env::var(COALESCING_ENV).ok().as_deref())
}

/// The kill switch's reading of its variable: anything but an explicit "off"
/// leaves coalescing on.
pub(super) fn enabled_by(value: Option<&str>) -> bool {
    value.is_none_or(|value| !matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

/// Run `fetch` — a `jj git fetch` described by `invocation` — or reuse a run
/// of the same fetch by another cube process that started after this call.
/// `fetch` keeps each caller's own retry and timeout policy; `deadline` bounds
/// the wait on another process's run.
pub(super) fn coalesced_fetch(
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    fetch: impl FnOnce() -> Result<String>,
) -> Result<()> {
    coalesced_fetch_with(coalescing_enabled(), database_path, invocation, deadline, fetch)
}

/// [`coalesced_fetch`] with the kill switch passed in, so tests can compare
/// both modes without touching the process environment.
pub(super) fn coalesced_fetch_with(
    enabled: bool,
    database_path: Option<&Path>,
    invocation: &CommandInvocation,
    deadline: Option<Instant>,
    fetch: impl FnOnce() -> Result<String>,
) -> Result<()> {
    if !enabled {
        return fetch().map(drop);
    }
    // Without a resolvable shared store there is nothing to share with.
    let Ok(store) = crate::lock::shared_repo_dir(&invocation.cwd) else {
        return fetch().map(drop);
    };
    let policy = WaitPolicy {
        max_wait: network_cmd_total_bound() + WAIT_SLACK,
        deadline,
    };
    let flight = SingleFlight::new(&store.join(COORDINATION_DIR), &fetch_key(invocation));
    match flight.run(policy, fetch) {
        Outcome::Led(result) => result.map(drop),
        Outcome::Joined { leader_pid } => {
            audit!(
                database_path,
                "workspace.fetch_coalesced",
                workspace_path = invocation.cwd.display().to_string(),
                args = invocation.args,
                leader_pid = leader_pid,
            );
            Ok(())
        }
        Outcome::Alone { reason, result } => {
            eprintln!(
                "cube: `{} {}` ran without fetch coalescing: {reason}",
                invocation.program,
                invocation.args.join(" "),
            );
            audit!(
                database_path,
                "workspace.fetch_coalescing_bypassed",
                workspace_path = invocation.cwd.display().to_string(),
                args = invocation.args,
                reason = reason.to_string(),
            );
            result.map(drop)
        }
        Outcome::DeadlineExceeded => Err(CubeError::DeadlineExceeded {
            program: invocation.program.clone(),
            args: invocation.args.clone(),
        }),
    }
}

/// Fetches coalesce only when they would do the same thing: the same program,
/// arguments (remote, branch filters) and extra environment. The store is
/// already fixed by the coordination directory. Distinct remotes or refspecs
/// never share a run.
fn fetch_key(invocation: &CommandInvocation) -> String {
    let mut env = invocation.env.clone();
    env.sort();
    serde_json::json!({
        "program": invocation.program,
        "args": invocation.args,
        "env": env,
    })
    .to_string()
}

/// How many callers have asked for the fetch `invocation` describes in its
/// store, so a test can tell when every concurrent caller is queued.
#[cfg(test)]
pub(super) fn requested_fetches(invocation: &CommandInvocation) -> u64 {
    let store = crate::lock::shared_repo_dir(&invocation.cwd).expect("a jj store");
    SingleFlight::new(&store.join(COORDINATION_DIR), &fetch_key(invocation))
        .requested()
        .unwrap_or(0)
}
