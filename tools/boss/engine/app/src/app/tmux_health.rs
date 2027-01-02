use super::*;

impl ServerState {
    pub(super) async fn start_tmux_health_monitor(self: &Arc<Self>) {
        let changes = boss_engine_runtime::tmux_health::subscribe();
        let mut servers = Vec::<boss_tmux::Tmux>::new();
        self.refresh_tmux_health(&mut servers).await;
        let weak = Arc::downgrade(self);
        let socket_path = self.tmux.socket_path.clone();
        use boss_engine_callback_loops as callbacks;
        let servers = Arc::new(tokio::sync::Mutex::new(servers));
        let mut changes = Some(changes);
        callbacks::spawn_custom(
            callbacks::TaskScope,
            callbacks::RegistrationSpec::new(
                "tmux_health_monitor",
                callbacks::CallbackKind::EventSubscriber,
                callbacks::Schedule::EventDriven {
                    initial_delay: Duration::ZERO,
                },
            ),
            None::<boss_tmux::Tmux>,
            move |observation| {
                let weak = weak.clone();
                let servers = servers.clone();
                async move {
                    let mut servers = servers.lock().await;
                    if let Some(tmux) = observation {
                        servers.retain(|old| old.socket_path() != tmux.socket_path());
                        servers.push(tmux);
                    }
                    let Some(state) = weak.upgrade() else {
                        return false;
                    };
                    state.refresh_tmux_health(&mut servers).await;
                    true
                }
            },
            move |callback| {
                let mut changes = changes.take().expect("tmux health monitor runs once");
                let socket_path = socket_path.clone();
                async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(30));
                    loop {
                        let observation = tokio::select! {
                            observation = changes.recv() => {
                                if let Ok(tmux) = &observation
                                    && tmux.socket_path().is_some_and(|path| path != socket_path)
                                {
                                    continue;
                                }
                                observation.ok()
                            }
                            _ = interval.tick() => None,
                        };
                        if !callback.invoke(observation).await {
                            return;
                        }
                    }
                }
            },
        );
    }

    async fn refresh_tmux_health(self: &Arc<Self>, servers: &mut Vec<boss_tmux::Tmux>) {
        use boss_engine_runtime::tmux_health::{SUSTAINED_FAILURE_REFRESHES as N, VersionProbe};
        let mut issues = Vec::new();
        let mut tracker = self.tmux.probe_tracker.lock().await;
        let mut installed_ok = false;
        match boss_tmux::Tmux::resolve(&self.tmux.socket_path) {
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
            let preflight =
                boss_engine_runtime::tmux_preflight::TmuxPreflight::probe_with_socket(&self.tmux.socket_path).await;
            self.apply_tmux_preflight_recovery(preflight).await;
        }
        let issues = merge_warnings(issues);
        let changed = {
            let mut current = self.tmux.health_issues.write().expect("tmux health lock poisoned");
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

    async fn apply_tmux_preflight_recovery(
        self: &Arc<Self>,
        preflight: boss_engine_runtime::tmux_preflight::TmuxPreflight,
    ) {
        if preflight.unavailable_reason().is_some() {
            return;
        }
        {
            let mut previous = self.tmux.preflight.write().expect("tmux preflight lock poisoned");
            if let Some(reason) = previous.unavailable_reason() {
                self.execution_coordinator.clear_dispatch_preflight_block_if(reason);
            }
            *previous = preflight;
        }
        crate::app::server::startup_attentions::clear_tmux_preflight_health_notices(self).await;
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
    use boss_work_db::WorkDbTestCreators;

    #[tokio::test]
    async fn repaired_preflight_clears_only_its_dispatch_block() {
        use boss_engine_runtime::tmux_preflight::TmuxPreflight;
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Tmux recovery")
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Active work")
                    .no_design_task(true)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        for replaced in [false, true] {
            *state.tmux.preflight.write().unwrap() = TmuxPreflight::Unavailable {
                reason: "tmux missing".to_owned(),
            };
            state.execution_coordinator.set_dispatch_preflight_block(Some(
                if replaced { "another capability" } else { "tmux missing" }.to_owned(),
            ));
            crate::app::server::startup_attentions::raise_tmux_preflight_attention(&state, "tmux missing").await;
            assert!(
                state
                    .work_db
                    .list_attention_items_for_work_item(&product.id)
                    .unwrap()
                    .iter()
                    .any(|item| item.status == "open")
            );
            state
                .apply_tmux_preflight_recovery(TmuxPreflight::Ready {
                    program: "/supported/tmux".into(),
                    version: boss_tmux::TmuxVersion { major: 3, minor: 8 },
                })
                .await;
            assert!(state.tmux.preflight.read().unwrap().unavailable_reason().is_none());
            assert_eq!(
                state.execution_coordinator.runtime_dispatch_preflight_block_reason(),
                replaced.then(|| "another capability".to_owned())
            );
            assert!(
                state
                    .work_db
                    .list_attention_items_for_work_item(&product.id)
                    .unwrap()
                    .iter()
                    .all(|item| item.status == "resolved")
            );
        }
    }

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
