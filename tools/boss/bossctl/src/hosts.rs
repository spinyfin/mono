//! `bossctl hosts` command definitions and handlers.
//!
//! Clap subcommand enums live next to the handlers that consume them so
//! `lib.rs` stays a dispatch table.

use std::path::PathBuf;

use anyhow::{Context, Result};
use boss_engine::host_registry::{Host, HostCapability};
use clap::Subcommand;

use crate::hosts_api::{self, HostCommand};
use boss_protocol::WrapperPushOutcome as EagerPushOutcome;
use boss_protocol_client_operator::v1::AddHostRequest;

#[derive(Subcommand, Debug)]
pub(crate) enum HostsAction {
    /// Register a new remote host. The host row is persisted to
    /// `state.db`, then provisioned: push the `boss-remote-run` wrapper,
    /// verify `cube` is invocable over non-interactive SSH, and discover
    /// the host's capabilities (`os=`, `arch=`, `gh-authed=`, `driver=…`) by probing
    /// it. The host is left enabled only if all of that succeeds;
    /// otherwise it is disabled with the reason on `last_error`.
    ///
    /// `--skip-wrapper-push` suppresses the whole provisioning step
    /// (offline / dry-run / test fixtures). A host registered that way is
    /// enabled but unverified and reports no discovered capabilities until
    /// something provisions it.
    Add {
        /// Unique identifier for this host (e.g. `zakalwe`).
        id: String,
        /// SSH target used to reach this host (alias or `user@host`).
        #[arg(long)]
        ssh_target: String,
        /// Number of concurrent worker slots on this host.
        #[arg(long, default_value_t = 1)]
        pool_size: i64,
        /// User-defined capability tags (e.g. `--tag os=macos --tag arch=arm64`).
        #[arg(long = "tag", value_name = "TAG")]
        tags: Vec<String>,
        /// Skip the eager wrapper push at registration. The host row
        /// is still created. Use when the host is offline at
        /// registration time; the lazy push at dispatch will catch up.
        #[arg(long)]
        skip_wrapper_push: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// List all registered hosts with their enabled state and capability count.
    List {
        /// Only show enabled hosts.
        #[arg(long)]
        enabled: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Show full details for a single host including all capabilities.
    Show {
        id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Re-run remote provisioning and capability discovery for a host.
    Probe {
        id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Add or remove user-defined capability tags on a host.
    Tag {
        #[command(subcommand)]
        action: HostsTagAction,
    },
    /// Enable a previously disabled host.
    Enable {
        id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Disable a host so no new work is dispatched to it.
    Disable {
        id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Remove a host from the registry. Fails for the built-in `local` host.
    Remove {
        id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum HostsTagAction {
    /// Add one or more user capability tags to a host.
    Add {
        id: String,
        /// Capability tag(s) to add (e.g. `os=macos`, `bazel=7`).
        #[arg(required = true)]
        tags: Vec<String>,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Remove one or more user capability tags from a host.
    Remove {
        id: String,
        /// Capability tag(s) to remove.
        #[arg(required = true)]
        tags: Vec<String>,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

pub(crate) async fn hosts_add(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    body: AddHostRequest,
) -> Result<()> {
    let AddHostRequest {
        id,
        ssh_target,
        pool_size,
        tags,
        skip_wrapper_push,
    } = body;
    let reply = hosts_api::call(
        socket_path,
        state_root.as_deref(),
        HostCommand::Add(AddHostRequest {
            id: id.clone(),
            ssh_target: ssh_target.clone(),
            pool_size,
            tags: tags.clone(),
            skip_wrapper_push,
        }),
    )
    .await?;
    let (host, push_outcome) = reply.required_host()?;
    let (host, caps) = snapshot_parts(host);
    if json {
        let mut obj = host_to_json(&host, &caps);
        if let Some(outcome) = push_outcome.as_ref() {
            obj["wrapper_push"] = serde_json::to_value(outcome).unwrap_or(serde_json::Value::Null);
        }
        println!("{}", obj);
    } else {
        println!("registered host {}", host.id);
        print_host_detail(&host, &caps);
        if let Some(outcome) = push_outcome.as_ref() {
            match outcome {
                EagerPushOutcome::Ok { version, capabilities } => {
                    println!("wrapper push: ok (version {version})");
                    println!("capability discovery: {}", capabilities.join(", "));
                }
                EagerPushOutcome::Skipped { reason } => {
                    println!("wrapper push: skipped ({reason})");
                }
                EagerPushOutcome::Failed { kind, detail } => {
                    println!(
                        "wrapper push: failed ({kind}) — host disabled. \
                         Fix the cause, then run `bossctl hosts probe {id}`.\n\
                         detail: {detail}"
                    );
                }
            }
        }
    }
    Ok(())
}

/// Re-run provisioning and discovery for an existing remote host.
pub(crate) async fn hosts_probe(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
) -> Result<()> {
    let reply = hosts_api::call(socket_path, state_root.as_deref(), HostCommand::Probe(id.clone())).await?;
    let (host, outcome) = reply.required_host()?;
    let (host, caps) = snapshot_parts(host);
    let outcome = outcome.context("engine response is missing wrapper_push")?;
    if json {
        let mut obj = host_to_json(&host, &caps);
        obj["wrapper_push"] = serde_json::to_value(&outcome).unwrap_or(serde_json::Value::Null);
        println!("{obj}");
    } else {
        match &outcome {
            EagerPushOutcome::Ok { capabilities, .. } => println!("probed host {id}: {}", capabilities.join(", ")),
            EagerPushOutcome::Skipped { reason } => println!("probe skipped: {reason}"),
            EagerPushOutcome::Failed { kind, detail } => {
                println!("probe failed ({kind}) — host disabled. detail: {detail}")
            }
        }
        print_host_detail(&host, &caps);
    }
    Ok(())
}

pub(crate) async fn hosts_list(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    only_enabled: bool,
) -> Result<()> {
    let hosts = hosts_api::call(socket_path, state_root.as_deref(), HostCommand::List(only_enabled))
        .await?
        .hosts
        .into_iter()
        .map(snapshot_parts)
        .collect::<Vec<_>>();
    if json {
        let arr: Vec<_> = hosts.iter().map(|(host, caps)| host_to_json(host, caps)).collect();
        println!("{}", serde_json::json!({ "hosts": arr }));
    } else if hosts.is_empty() {
        println!("no hosts registered");
    } else {
        for (host, caps) in &hosts {
            print_host_short(host, caps);
        }
    }
    Ok(())
}

pub(crate) async fn hosts_show(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
) -> Result<()> {
    let found = hosts_api::call(socket_path, state_root.as_deref(), HostCommand::Get(id.clone()))
        .await?
        .hosts
        .pop()
        .map(snapshot_parts);
    match found {
        None => {
            if json {
                println!("{}", serde_json::json!({ "host": null, "id": id }));
            } else {
                println!("host not found: {id}");
            }
        }
        Some((host, caps)) => {
            if json {
                println!("{}", host_to_json(&host, &caps));
            } else {
                print_host_detail(&host, &caps);
            }
        }
    }
    Ok(())
}

pub(crate) async fn hosts_tag_add(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
    tags: Vec<String>,
) -> Result<()> {
    let (host, caps) = snapshot_parts(
        hosts_api::call(
            socket_path,
            state_root.as_deref(),
            HostCommand::Tags(id.clone(), tags.clone(), Vec::new()),
        )
        .await?
        .required_host()?
        .0,
    );
    if json {
        println!("{}", host_to_json(&host, &caps));
    } else {
        println!("added {} tag(s) to host {id}", tags.len());
        print_host_detail(&host, &caps);
    }
    Ok(())
}

pub(crate) async fn hosts_tag_remove(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
    tags: Vec<String>,
) -> Result<()> {
    let (host, caps) = snapshot_parts(
        hosts_api::call(
            socket_path,
            state_root.as_deref(),
            HostCommand::Tags(id.clone(), Vec::new(), tags.clone()),
        )
        .await?
        .required_host()?
        .0,
    );
    if json {
        println!("{}", host_to_json(&host, &caps));
    } else {
        println!("removed {} tag(s) from host {id}", tags.len());
        print_host_detail(&host, &caps);
    }
    Ok(())
}

pub(crate) async fn hosts_set_enabled(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
    enabled: bool,
) -> Result<()> {
    let (host, caps) = snapshot_parts(
        hosts_api::call(
            socket_path,
            state_root.as_deref(),
            HostCommand::SetEnabled(id.clone(), enabled),
        )
        .await?
        .required_host()?
        .0,
    );
    if json {
        println!("{}", host_to_json(&host, &caps));
    } else {
        let verb = if enabled { "enabled" } else { "disabled" };
        println!("{verb} host {id}");
    }
    Ok(())
}

pub(crate) async fn hosts_remove(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    id: String,
) -> Result<()> {
    hosts_api::call(socket_path, state_root.as_deref(), HostCommand::Remove(id.clone())).await?;
    if json {
        println!("{}", serde_json::json!({ "status": "removed", "id": id }));
    } else {
        println!("removed host {id}");
    }
    Ok(())
}

fn snapshot_parts(host: boss_protocol::HostSnapshot) -> (Host, Vec<HostCapability>) {
    let caps = host
        .capabilities
        .into_iter()
        .map(|cap| HostCapability {
            host_id: host.id.clone(),
            capability: cap.capability,
            source: cap.source,
        })
        .collect();
    (
        Host {
            id: host.id,
            ssh_target: host.ssh_target,
            pool_size: host.pool_size,
            enabled: host.enabled,
            last_seen_at: host.last_seen_at,
            last_error_text: host.last_error_text,
            consecutive_failures: host.consecutive_failures,
            created_at: host.created_at,
        },
        caps,
    )
}

fn host_to_json(host: &Host, caps: &[HostCapability]) -> serde_json::Value {
    serde_json::json!({
        "id": host.id,
        "ssh_target": host.ssh_target,
        "pool_size": host.pool_size,
        "enabled": host.enabled,
        "last_seen_at": host.last_seen_at,
        "last_error_text": host.last_error_text,
        "consecutive_failures": host.consecutive_failures,
        "created_at": host.created_at,
        "capabilities": caps.iter().map(|c| serde_json::json!({
            "capability": c.capability,
            "source": c.source,
        })).collect::<Vec<_>>(),
    })
}

fn print_host_short(host: &Host, caps: &[HostCapability]) {
    println!("{}", format_host_short(host, caps));
}

/// Render the single-line `hosts list` summary for a host. Pure so it can
/// be unit-tested without capturing stdout; `print_host_short` is the
/// stdout-writing wrapper.
fn format_host_short(host: &Host, caps: &[HostCapability]) -> String {
    let enabled = if host.enabled { "enabled" } else { "disabled" };
    let target = host.ssh_target.as_deref().unwrap_or("(local)");
    format!(
        "{}  {}  pool={}  caps={}  target={}",
        host.id,
        enabled,
        host.pool_size,
        caps.len(),
        target,
    )
}

fn print_host_detail(host: &Host, caps: &[HostCapability]) {
    print!("{}", format_host_detail(host, caps));
}

/// Render the multi-line `hosts show` detail block for a host. Pure so it
/// can be unit-tested without capturing stdout; `print_host_detail` is the
/// stdout-writing wrapper. The returned string ends with a trailing
/// newline so it renders identically to the original per-line prints.
fn format_host_detail(host: &Host, caps: &[HostCapability]) -> String {
    use std::fmt::Write as _;

    let enabled = if host.enabled { "enabled" } else { "disabled" };
    let mut out = String::new();
    let _ = writeln!(out, "host {}", host.id);
    let _ = writeln!(out, "  status:      {enabled}");
    let _ = writeln!(out, "  pool_size:   {}", host.pool_size);
    if let Some(t) = &host.ssh_target {
        let _ = writeln!(out, "  ssh_target:  {t}");
    }
    let _ = writeln!(out, "  created_at:  {}", host.created_at);
    if let Some(s) = &host.last_seen_at {
        let _ = writeln!(out, "  last_seen:   {s}");
    }
    if let Some(e) = &host.last_error_text {
        let _ = writeln!(out, "  last_error:  {e}");
    }
    if host.consecutive_failures > 0 {
        let _ = writeln!(out, "  consecutive_failures: {}", host.consecutive_failures);
    }
    if caps.is_empty() {
        let _ = writeln!(out, "  capabilities: (none)");
    } else {
        let _ = writeln!(out, "  capabilities:");
        for cap in caps {
            let _ = writeln!(out, "    {} [{}]", cap.capability, cap.source);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Build a `Host` fixture. Callers override the fields that matter to
    /// each test (ssh_target, last_seen_at, last_error_text,
    /// consecutive_failures, enabled) so the formatting/serialization
    /// branches can be exercised independently of a live database.
    fn host() -> Host {
        Host {
            id: "h1".to_owned(),
            ssh_target: Some("user@example.com".to_owned()),
            pool_size: 4,
            enabled: true,
            last_seen_at: None,
            last_error_text: None,
            consecutive_failures: 0,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    fn cap(host_id: &str, capability: &str, source: &str) -> HostCapability {
        HostCapability {
            host_id: host_id.to_owned(),
            capability: capability.to_owned(),
            source: source.to_owned(),
        }
    }

    // ---- host_to_json ------------------------------------------------------

    #[test]
    fn json_has_expected_shape_and_values() {
        let mut h = host();
        h.last_seen_at = Some("2026-02-02T00:00:00Z".to_owned());
        h.last_error_text = Some("boom".to_owned());
        h.consecutive_failures = 2;
        let caps = [cap("h1", "gpu", "user"), cap("h1", "linux", "probe")];

        let v = host_to_json(&h, &caps);

        assert_eq!(
            v,
            json!({
                "id": "h1",
                "ssh_target": "user@example.com",
                "pool_size": 4,
                "enabled": true,
                "last_seen_at": "2026-02-02T00:00:00Z",
                "last_error_text": "boom",
                "consecutive_failures": 2,
                "created_at": "2026-01-01T00:00:00Z",
                "capabilities": [
                    {"capability": "gpu", "source": "user"},
                    {"capability": "linux", "source": "probe"},
                ],
            })
        );
    }

    #[test]
    fn json_encodes_none_fields_as_null() {
        let mut h = host();
        h.ssh_target = None;
        h.last_seen_at = None;
        h.last_error_text = None;
        h.enabled = false;

        let v = host_to_json(&h, &[]);

        assert_eq!(v["ssh_target"], serde_json::Value::Null);
        assert_eq!(v["last_seen_at"], serde_json::Value::Null);
        assert_eq!(v["last_error_text"], serde_json::Value::Null);
        assert_eq!(v["enabled"], json!(false));
    }

    #[test]
    fn json_empty_capabilities_is_empty_array() {
        let v = host_to_json(&host(), &[]);
        assert_eq!(v["capabilities"], json!([]));
    }

    #[test]
    fn json_capabilities_preserve_capability_and_source_per_entry() {
        let caps = [
            cap("h1", "gpu", "user"),
            cap("h1", "cuda", "probe"),
            cap("h1", "linux", "probe"),
        ];

        let v = host_to_json(&host(), &caps);

        let arr = v["capabilities"].as_array().expect("capabilities is an array");
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0], json!({"capability": "gpu", "source": "user"}));
        assert_eq!(arr[1], json!({"capability": "cuda", "source": "probe"}));
        assert_eq!(arr[2], json!({"capability": "linux", "source": "probe"}));
        // The DB-only `host_id` field is intentionally not surfaced.
        assert!(arr[0].get("host_id").is_none());
    }

    #[test]
    fn json_consecutive_failures_zero_is_emitted() {
        let v = host_to_json(&host(), &[]);
        assert_eq!(v["consecutive_failures"], json!(0));
    }

    // ---- format_host_short -------------------------------------------------

    #[test]
    fn short_line_enabled_with_target() {
        let caps = [cap("h1", "gpu", "user")];
        let line = format_host_short(&host(), &caps);
        assert_eq!(line, "h1  enabled  pool=4  caps=1  target=user@example.com");
    }

    #[test]
    fn short_line_disabled_label() {
        let mut h = host();
        h.enabled = false;
        let line = format_host_short(&h, &[]);
        assert!(line.contains("  disabled  "), "line was: {line}");
        assert!(line.contains("caps=0"), "line was: {line}");
    }

    #[test]
    fn short_line_none_target_renders_local() {
        let mut h = host();
        h.ssh_target = None;
        let line = format_host_short(&h, &[]);
        assert!(line.ends_with("target=(local)"), "line was: {line}");
    }

    // ---- format_host_detail ------------------------------------------------

    #[test]
    fn detail_enabled_with_target_and_caps() {
        let mut h = host();
        h.last_seen_at = Some("seen-ts".to_owned());
        let caps = [cap("h1", "gpu", "user"), cap("h1", "linux", "probe")];

        let out = format_host_detail(&h, &caps);

        assert_eq!(
            out,
            "host h1\n\
             \x20 status:      enabled\n\
             \x20 pool_size:   4\n\
             \x20 ssh_target:  user@example.com\n\
             \x20 created_at:  2026-01-01T00:00:00Z\n\
             \x20 last_seen:   seen-ts\n\
             \x20 capabilities:\n\
             \x20   gpu [user]\n\
             \x20   linux [probe]\n"
        );
    }

    #[test]
    fn detail_disabled_label() {
        let mut h = host();
        h.enabled = false;
        let out = format_host_detail(&h, &[]);
        assert!(out.contains("  status:      disabled\n"), "out was:\n{out}");
    }

    #[test]
    fn detail_none_target_omits_ssh_target_line() {
        let mut h = host();
        h.ssh_target = None;
        let out = format_host_detail(&h, &[]);
        assert!(!out.contains("ssh_target:"), "out was:\n{out}");
    }

    #[test]
    fn detail_omits_last_seen_and_last_error_when_none() {
        let h = host(); // last_seen_at / last_error_text default to None
        let out = format_host_detail(&h, &[]);
        assert!(!out.contains("last_seen:"), "out was:\n{out}");
        assert!(!out.contains("last_error:"), "out was:\n{out}");
    }

    #[test]
    fn detail_includes_last_error_when_present() {
        let mut h = host();
        h.last_error_text = Some("connection refused".to_owned());
        let out = format_host_detail(&h, &[]);
        assert!(out.contains("  last_error:  connection refused\n"), "out was:\n{out}");
    }

    #[test]
    fn detail_consecutive_failures_gated_on_positive() {
        let mut h = host();
        h.consecutive_failures = 0;
        assert!(
            !format_host_detail(&h, &[]).contains("consecutive_failures"),
            "zero failures must not be shown"
        );

        h.consecutive_failures = 3;
        let out = format_host_detail(&h, &[]);
        assert!(out.contains("  consecutive_failures: 3\n"), "out was:\n{out}");
    }

    #[test]
    fn detail_empty_capabilities_renders_none_marker() {
        let out = format_host_detail(&host(), &[]);
        assert!(out.contains("  capabilities: (none)\n"), "out was:\n{out}");
        assert!(!out.contains("  capabilities:\n"), "out was:\n{out}");
    }

    #[test]
    fn detail_lists_each_capability_with_source() {
        let caps = [cap("h1", "gpu", "user"), cap("h1", "linux", "probe")];
        let out = format_host_detail(&host(), &caps);
        assert!(out.contains("  capabilities:\n"), "out was:\n{out}");
        assert!(out.contains("    gpu [user]\n"), "out was:\n{out}");
        assert!(out.contains("    linux [probe]\n"), "out was:\n{out}");
        assert!(!out.contains("(none)"), "out was:\n{out}");
    }
}
