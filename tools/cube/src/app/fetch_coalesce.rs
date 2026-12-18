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
use sha2::{Digest, Sha256};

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
    coalescing_enabled_from(
        std::env::var(COALESCING_ENV).ok().as_deref(),
        std::env::var_os("CUBE_FETCH_COALESCING_FLAGS").as_deref(),
    )
}

pub(super) fn coalescing_enabled_from(explicit: Option<&str>, flags_path: Option<&std::ffi::OsStr>) -> bool {
    if let Some(value) = explicit.filter(|value| !value.trim().is_empty()) {
        return enabled_by(Some(value));
    }
    if let Some(path) = flags_path.filter(|path| !path.is_empty()) {
        // The engine atomically replaces this file on every runtime change.
        // An unreadable control file conservatively restores independent fetches.
        return enabled_from_flags(Path::new(path));
    }
    true
}

pub(super) fn enabled_from_flags(path: &Path) -> bool {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    toml::from_str::<toml::Table>(&text).ok().is_some_and(|flags| {
        flags
            .get("cube_fetch_coalescing")
            .is_none_or(|value| value.as_bool() == Some(true))
    })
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
    let Some(key) = fetch_key(invocation, deadline) else {
        return fetch().map(drop);
    };
    let flight = SingleFlight::new(&store.join(COORDINATION_DIR), &key);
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

/// Snapshot effective jj/git configuration as well as the inherited environment.
/// If either cannot be inspected, fetching independently preserves correctness.
pub(super) fn fetch_key(invocation: &CommandInvocation, deadline: Option<Instant>) -> Option<String> {
    let mut env: std::collections::BTreeMap<_, _> = std::env::vars_os().collect();
    for (key, value) in &invocation.env {
        env.insert(key.into(), value.into());
    }
    let program = which::which_in(
        &invocation.program,
        env.get(std::ffi::OsStr::new("PATH")),
        &invocation.cwd,
    )
    .ok()?;
    let program = std::fs::canonicalize(program).ok()?;
    let config = config_output(
        std::process::Command::new(&program)
            .args(["config", "list", "--include-defaults"])
            .current_dir(&invocation.cwd)
            .envs(&env),
        deadline,
    )?;
    if !config.status.success() {
        return None;
    }
    let git_dir = crate::lock::shared_git_dir(&invocation.cwd).ok()?;
    let git = which::which_in("git", env.get(std::ffi::OsStr::new("PATH")), &invocation.cwd).ok()?;
    let git = std::fs::canonicalize(git).ok()?;
    let git_config = config_output(
        std::process::Command::new(&git)
            .arg("--git-dir")
            .arg(&git_dir)
            .args(["config", "--list"])
            .current_dir(&invocation.cwd)
            .envs(&env),
        deadline,
    )?;
    if !git_config.status.success() {
        return None;
    }
    let args = normalize_fetch_args(&invocation.args, &config.stdout);
    let jj_config = effective_jj_fetch_config(&config.stdout);
    let env: Vec<_> = env
        .into_iter()
        .filter(|(key, _)| {
            let key = key.to_string_lossy();
            is_key_env_var(&key, invocation)
        })
        .map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect::<Option<_>>()?;
    let request = serde_json::json!({
        "program": program,
        "git_program": git,
        "args": args,
        "env": env,
        "jj_config": jj_config,
        "git_config": git_config.stdout,
    })
    .to_string();
    // Effective configuration may contain credentials; never persist it.
    Some(format!("{:x}", Sha256::digest(request.as_bytes())))
}

/// Whether an environment variable can affect fetch behavior beyond the
/// resolved executables and effective jj/git config already captured in the key.
fn is_key_env_var(key: &str, invocation: &CommandInvocation) -> bool {
    if key.starts_with("GIT_TRACE")
        || key.starts_with("XDG_")
        || matches!(
            key,
            "HOME" | "PATH" | "JJ_CONFIG" | "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM"
        )
    {
        return false;
    }
    key.starts_with("JJ_")
        || key.starts_with("GIT_")
        || matches!(
            key,
            "SSH_AUTH_SOCK"
                | "SSH_ASKPASS"
                | "SSH_ASKPASS_REQUIRE"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "NO_PROXY"
                | "ALL_PROXY"
                | "http_proxy"
                | "https_proxy"
                | "no_proxy"
                | "all_proxy"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
                | "CURL_CA_BUNDLE"
                | "NETRC"
        )
        || invocation.env.iter().any(|(name, _)| key == name.as_str())
}

/// Normalize `jj git fetch` without explicit remotes against effective
/// `git.fetch` remotes so bare `jj git fetch` coalesces with equivalent
/// `jj git fetch --remote <name>` calls.
fn normalize_fetch_args(args: &[String], jj_config_stdout: &[u8]) -> Vec<String> {
    if args.len() == 2
        && args[0] == "git"
        && args[1] == "fetch"
        && let Some(remotes) = effective_jj_fetch_remotes(jj_config_stdout)
    {
        let mut normalized = Vec::with_capacity(2 + remotes.len() * 2);
        normalized.push("git".to_owned());
        normalized.push("fetch".to_owned());
        for remote in remotes {
            normalized.push("--remote".to_owned());
            normalized.push(remote);
        }
        return normalized;
    }
    let mut normalized = Vec::with_capacity(args.len());
    for arg in args {
        if let Some(remote) = arg.strip_prefix("--remote=") {
            normalized.push("--remote".to_owned());
            normalized.push(remote.to_owned());
        } else {
            normalized.push(arg.clone());
        }
    }
    normalized
}

fn effective_jj_fetch_config(jj_config_stdout: &[u8]) -> serde_json::Value {
    let Some(text) = std::str::from_utf8(jj_config_stdout).ok() else {
        return serde_json::json!(jj_config_stdout);
    };
    let Ok(table) = toml::from_str::<toml::Table>(text) else {
        return serde_json::json!(jj_config_stdout);
    };
    let mut relevant = toml::Table::new();
    for section in ["git", "remotes"] {
        if let Some(value) = table.get(section) {
            relevant.insert(section.to_owned(), value.clone());
        }
    }
    serde_json::json!(relevant)
}

fn effective_jj_fetch_remotes(jj_config_stdout: &[u8]) -> Option<Vec<String>> {
    let text = std::str::from_utf8(jj_config_stdout).ok()?;
    let table: toml::Table = toml::from_str(text).ok()?;
    let fetch = table
        .get("git")
        .and_then(toml::Value::as_table)
        .and_then(|git| git.get("fetch"));
    match fetch {
        None => Some(vec!["origin".to_owned()]),
        Some(toml::Value::String(remote)) => Some(vec![remote.clone()]),
        Some(toml::Value::Array(items)) => items.iter().map(|item| item.as_str().map(str::to_owned)).collect(),
        Some(_) => None,
    }
}

fn config_output(command: &mut std::process::Command, deadline: Option<Instant>) -> Option<std::process::Output> {
    let bound = Duration::from_secs(5);
    let bound = deadline.map_or(bound, |deadline| {
        bound.min(deadline.saturating_duration_since(Instant::now()))
    });
    if bound.is_zero() {
        return None;
    }
    process_runner::output_blocking_timeout_in_group(command, bound, |_| {}).ok()
}

/// How many callers have asked for the fetch `invocation` describes in its
/// store, so a test can tell when every concurrent caller is queued.
#[cfg(test)]
pub(super) fn requested_fetches(invocation: &CommandInvocation) -> u64 {
    let store = crate::lock::shared_repo_dir(&invocation.cwd).expect("a jj store");
    SingleFlight::new(
        &store.join(COORDINATION_DIR),
        &fetch_key(invocation, None).expect("effective fetch configuration"),
    )
    .requested()
    .unwrap_or(0)
}
