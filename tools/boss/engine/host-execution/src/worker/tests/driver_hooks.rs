use super::*;
use boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_TOML_ENV;

/// A store for a host that reports observation paths, as the spoke daemon does.
#[derive(Default)]
pub(super) struct ObservingStore {
    pub(super) inner: MemoryStore,
    root: PathBuf,
}

impl ExecutionStore for ObservingStore {
    fn observation_paths(&self) -> Option<(PathBuf, PathBuf)> {
        Some((self.root.join("events.sock"), "/test/boss-event".into()))
    }
    fn load(&self, run_id: &str, spawn_token: &str) -> Result<Option<Vec<u8>>> {
        self.inner.load(run_id, spawn_token)
    }
    fn save(&self, run_id: &str, spawn_token: &str, bytes: &[u8]) -> Result<()> {
        self.inner.save(run_id, spawn_token, bytes)
    }
    fn assigned(&self) -> Result<Vec<Vec<u8>>> {
        self.inner.assigned()
    }
}

pub(super) async fn observing_supervisor(root: &Path, fake: Arc<FakeTmux>) -> Supervisor<ListingCube, ObservingStore> {
    let store = ObservingStore {
        root: root.into(),
        ..Default::default()
    };
    supervisor_with(root, fake, store).await
}

/// A supervisor whose private-home root is its own fresh directory, as the
/// Grok driver requires.
pub(super) async fn grok_observing_supervisor(
    root: &Path,
    fake: Arc<FakeTmux>,
) -> Supervisor<ListingCube, ObservingStore> {
    let mut supervisor = observing_supervisor(root, fake).await;
    supervisor.homes_root = homes::pin(&root.join("homes")).unwrap();
    supervisor
}

fn driver_command(driver_id: &str, flags_toml: &str) -> Command {
    let mut command = spawn_command();
    if let Some(command::Body::Spawn(spawn)) = &mut command.body {
        spawn.driver_id = driver_id.into();
        spawn.env.push(boss_protocol_spoke::v1::Env {
            name: FEATURE_FLAGS_TOML_ENV.into(),
            value: flags_toml.into(),
        });
    }
    command
}

fn record(supervisor: &Supervisor<ListingCube, ObservingStore>) -> ExecutionRecord {
    stored(&supervisor.store.inner)
}

#[tokio::test]
async fn driver_owned_hook_drivers_are_refused_before_a_home_is_provisioned() {
    for driver_id in ["grok", "agy", "agy-3p"] {
        let root = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeTmux::default());
        let supervisor = grok_observing_supervisor(root.path(), fake.clone()).await;
        let _env = grok_env(&homes::grok_root(&supervisor.homes_root), root.path());

        let result = supervisor.execute(&driver_command(driver_id, ""), false, 1).await;

        assert_eq!(result.code, ResultCode::Rejected as i32, "{}", result.reason);
        assert!(
            result
                .reason
                .contains(&format!("driver `{driver_id}` installs its own progress hooks")),
            "{}",
            result.reason
        );
        let record = record(&supervisor);
        assert_eq!(record.phase, Phase::Terminal);
        assert!(record.reclaimed);
        assert!(record.runtime_state.is_none() && record.home.is_none(), "{driver_id}");
        assert!(!homes::grok_root(&supervisor.homes_root).join("run-test").exists());
        assert!(fake.launches.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn replica_kill_switch_restores_the_rejection_after_provisioning() {
    let root = tempfile::tempdir().unwrap();
    let supervisor = grok_observing_supervisor(root.path(), Arc::new(FakeTmux::default())).await;
    let _env = grok_env(&homes::grok_root(&supervisor.homes_root), root.path());
    let command = driver_command("grok", "spoke_driver_owned_hook_refusal = false\n");

    let result = supervisor.execute(&command, false, 1).await;

    assert_eq!(result.code, ResultCode::Rejected as i32, "{}", result.reason);
    assert_eq!(
        result.reason,
        "driver-owned hook installation requires provisioned worker policy"
    );
    assert!(record(&supervisor).home.is_some(), "the home was provisioned first");
}

#[tokio::test]
async fn settings_file_hook_drivers_still_spawn_on_an_observing_host() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeTmux::default());
    let supervisor = observing_supervisor(root.path(), fake.clone()).await;

    let result = supervisor.execute(&driver_command("claude", ""), false, 1).await;

    assert_eq!(result.code, ResultCode::Ok as i32, "{}", result.reason);
    assert_eq!(fake.launches.lock().unwrap().len(), 1);
    assert!(record(&supervisor).observation.is_some());
}

/// These tail a file. Kiro in particular must not be asked for its wiring
/// before it has a home, where it falls back to a driver-owned declaration.
#[test]
fn file_tail_drivers_are_not_refused_before_provisioning() {
    let config = boss_engine_driver::ProgressObservationConfig {
        events_socket_path: "/tmp/events.sock".into(),
        forwarder_binary: "/test/boss-event".into(),
        lease_id: "lease".into(),
        run_id: "unprovisioned".into(),
        workspace_path: "/tmp/workspace".into(),
    };
    for driver_id in ["codex", "kiro"] {
        let driver = DriverRegistry::default().require_for_guard(driver_id).unwrap().clone();
        let refused = super::super::driver_hooks::refusal(driver_id, driver.as_ref(), &config, &BTreeMap::new());
        assert_eq!(refused, None, "{driver_id}");
    }
}

#[tokio::test]
async fn grok_interrupt_honors_the_live_replica_kill_switch() {
    for (flags, expected_key) in [
        ("", "C-c"),
        (
            "grok_mid_turn_delivery = true
",
            "C-c",
        ),
        (
            "grok_mid_turn_delivery = false
",
            "Escape",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeTmux::default());
        live(&fake);
        let supervisor = observing_supervisor(root.path(), fake.clone()).await;
        seed(&supervisor.store.inner, Phase::Alive);
        let mut record = stored(&supervisor.store.inner);
        record.driver_id = "grok".into();
        supervisor
            .store
            .inner
            .save("run-test", "token", &serde_json::to_vec(&record).unwrap())
            .unwrap();
        std::fs::write(root.path().join("events.feature-flags.toml"), flags).unwrap();

        let result = supervisor
            .execute(&deliver_command("interrupt", DeliveryKind::Interrupt, ""), false, 1)
            .await;
        assert_eq!(result.code, ResultCode::Ok as i32, "{flags:?}: {}", result.reason);
        let sent = fake.sent.lock().unwrap();
        assert_eq!(
            sent.last().and_then(|args| args.last()).map(String::as_str),
            Some(expected_key),
            "{flags:?}: {sent:?}"
        );
    }
}
