use super::*;

impl ServerState {
    pub(super) async fn start_tmux_health_monitor(self: &Arc<Self>) {
        let mut changes = boss_engine_runtime::tmux_health::subscribe();
        let mut servers = Vec::<boss_tmux::Tmux>::new();
        self.refresh_tmux_health(&mut servers).await;
        let weak = Arc::downgrade(self);
        let socket_path = self.tmux_socket_path.clone();
        boss_task_scope::spawn(async move {
            // Also notice executable upgrades or external server replacements
            // while no worker is spawning. Lifecycle notifications refresh sooner.
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    observation = changes.recv() => {
                        if let Ok(tmux) = observation {
                            if tmux.socket_path().is_some_and(|path| path != socket_path) { continue; }
                            servers.retain(|old| old.socket_path() != tmux.socket_path());
                            servers.push(tmux);
                        }
                    }
                    _ = interval.tick() => {}
                }
                let Some(state) = weak.upgrade() else { return };
                state.refresh_tmux_health(&mut servers).await;
            }
        });
    }

    async fn refresh_tmux_health(self: &Arc<Self>, servers: &mut Vec<boss_tmux::Tmux>) {
        use boss_engine_runtime::tmux_health::{SUSTAINED_FAILURE_REFRESHES as N, VersionProbe};
        let mut issues = Vec::new();
        let mut tracker = self.tmux_probe_tracker.lock().await;
        let mut installed_ok = false;
        match boss_tmux::Tmux::resolve(&self.tmux_socket_path) {
            Ok(tmux) => {
                let probe = boss_engine_runtime::tmux_health::probe_installed(&tmux).await;
                installed_ok = installed_probe_clears_health_notice(&probe);
                issues.extend(tracker.evaluate("Installed tmux", probe, N));
                servers.retain(|old| old.socket_path() != tmux.socket_path());
                servers.push(tmux);
            }
            Err(error) => issues.extend(tracker.evaluate(
                "Installed tmux",
                VersionProbe::Failed(format!("version probe failed: {error}")),
                N,
            )),
        }
        for server in servers.iter() {
            let probe = boss_engine_runtime::tmux_health::probe_server(server).await;
            issues.extend(tracker.evaluate("Running tmux server", probe, N));
        }
        drop(tracker);
        if installed_ok {
            crate::app::server::startup_attentions::clear_tmux_preflight_health_notices(self).await;
        }
        let issues = merge_warnings(issues);
        let changed = {
            let mut current = self.tmux_health_issues.write().expect("tmux health lock poisoned");
            if *current == issues {
                false
            } else {
                *current = issues;
                true
            }
        };
        if changed {
            self.broadcast_engine_health().await;
        }
    }
}

/// Clear the product-level tmux notice only when preflight would classify
/// the installed binary as dispatch-ready. A parseable version below the
/// minimum still blocks dispatch, so it must leave the notice in place.
fn installed_probe_clears_health_notice(probe: &boss_engine_runtime::tmux_health::VersionProbe) -> bool {
    match probe {
        boss_engine_runtime::tmux_health::VersionProbe::Version(output) => {
            boss_engine_runtime::tmux_preflight::installed_version_is_dispatch_ready(output)
        }
        _ => false,
    }
}

// The app identifies issues by kind; retain evidence from every source of a kind in one entry.
fn merge_warnings(issues: Vec<boss_protocol::EngineHealthIssue>) -> Vec<boss_protocol::EngineHealthIssue> {
    let mut merged: Vec<boss_protocol::EngineHealthIssue> = Vec::new();
    for issue in issues {
        match merged.iter_mut().find(|existing| existing.kind == issue.kind) {
            Some(existing) => {
                existing.body.push_str("\n\n");
                existing.body.push_str(&issue.body);
            }
            None => merged.push(issue),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_and_running_versions_merge_into_one_issue() {
        for (installed, server, expected_sources) in [
            ("3.8", Some("3.6a"), vec!["Running tmux server"]),
            ("3.8", Some("3.8"), vec![]),
            ("3.6a", None, vec!["Installed tmux"]),
            ("3.6a", Some("3.7"), vec!["Installed tmux", "Running tmux server"]),
        ] {
            let mut warnings = Vec::new();
            warnings.extend(boss_engine_runtime::tmux_health::version_warning(
                "Installed tmux",
                &format!("tmux {installed}"),
            ));
            if let Some(server) = server {
                warnings.extend(boss_engine_runtime::tmux_health::version_warning(
                    "Running tmux server",
                    &format!("tmux {server}"),
                ));
            }
            let merged = merge_warnings(warnings);
            assert_eq!(merged.len(), usize::from(!expected_sources.is_empty()));
            for source in expected_sources {
                assert!(merged[0].body.contains(source), "{installed} / {server:?}: {source}");
            }
        }
    }

    #[test]
    fn unsupported_parseable_tmux_keeps_the_health_notice() {
        use boss_engine_runtime::tmux_health::VersionProbe;
        assert!(!installed_probe_clears_health_notice(&VersionProbe::Version(
            "tmux 3.1".to_owned()
        )));
        assert!(!installed_probe_clears_health_notice(&VersionProbe::Failed(
            "version probe failed".to_owned()
        )));
        assert!(installed_probe_clears_health_notice(&VersionProbe::Version(
            "tmux 3.2".to_owned()
        )));
        assert!(installed_probe_clears_health_notice(&VersionProbe::Version(
            "tmux 3.8".to_owned()
        )));
    }
}
