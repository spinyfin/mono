use super::*;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;

/// Entry point used only by child test processes, under the parent Bazel sandbox.
#[test]
fn independent_fetch_caller() {
    let Some(plan) = std::env::var_os("CUBE_FETCH_TEST_PLAN") else {
        return;
    };
    let plan: serde_json::Value = serde_json::from_slice(&std::fs::read(plan).unwrap()).unwrap();
    let string = |key: &str| plan[key].as_str().unwrap();
    let runner = TracedJj {
        binary: string("binary").into(),
        config: string("config").into(),
        trace: Some(string("trace").into()),
    };
    let args: Vec<&str> = plan["args"]
        .as_array()
        .map(|items| items.iter().map(|v| v.as_str().unwrap()).collect())
        .unwrap_or_else(|| vec!["git", "fetch"]);
    let mut fetch = RealCommandRunner::invocation(Path::new(string("workspace")), string("binary"), &args);
    // Configuration is inherited, just as it is in independent Cube processes.
    fetch.env.clear();
    let enabled = || {
        if plan["runtime"].as_bool().unwrap_or(false) {
            crate::app::fetch_coalesce::coalescing_enabled()
        } else {
            plan["enabled"].as_bool().unwrap()
        }
    };
    coalesced_fetch_with(enabled(), None, &fetch, None, || {
        let result = run_jj_network(&runner, None, &fetch);
        if let Some(marker) = plan["marker"].as_str() {
            std::fs::write(marker, "").unwrap();
            wait_for("parent release", || Path::new(string("gate")).exists());
        }
        result
    })
    .expect("child fetch");
    if plan["runtime"].as_bool().unwrap_or(false) {
        coalesced_fetch_with(enabled(), None, &fetch, None, || run_jj_network(&runner, None, &fetch)).unwrap();
    }
    let revision = plan["revision"].as_str().unwrap_or("main@origin");
    let head = runner
        .run(&RealCommandRunner::invocation(
            Path::new(string("workspace")),
            "jj",
            &["log", "--no-graph", "-r", revision, "-T", "commit_id"],
        ))
        .unwrap();
    std::fs::write(string("head"), head).unwrap();
}

pub(super) fn spawn_fetch(
    store: &Store,
    index: usize,
    enabled: bool,
    gate: Option<(&Path, &Path)>,
) -> std::process::Child {
    let plan = store.marker(&format!("plan-{index}.json"));
    std::fs::write(
        &plan,
        serde_json::to_vec(&serde_json::json!({
            "workspace": store.workspaces[index], "binary": store.binary, "config": store.config,
            "trace": store.trace_dir().join(format!("caller-{index}")), "enabled": enabled,
            "head": store.marker(&format!("head-{index}")),
            "marker": gate.map(|pair| pair.0), "gate": gate.map(|pair| pair.1),
        }))
        .unwrap(),
    )
    .unwrap();
    spawn_plan(&plan, &store.config, None)
}

pub(super) fn spawn_fetch_with_args(
    store: &Store,
    index: usize,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> std::process::Child {
    let plan = store.marker(&format!("plan-{index}.json"));
    std::fs::write(
        &plan,
        serde_json::to_vec(&serde_json::json!({
            "workspace": store.workspaces[index], "binary": store.binary, "config": store.config,
            "trace": store.trace_dir().join(format!("caller-{index}")), "enabled": true,
            "head": store.marker(&format!("head-{index}")),
            "args": args,
        }))
        .unwrap(),
    )
    .unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "app::tests::fetch_coalesce_tests::process_tests::independent_fetch_caller",
            "--nocapture",
        ])
        .env("CUBE_FETCH_TEST_PLAN", &plan)
        .env("JJ_CONFIG", &store.config);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.process_group(0).spawn().unwrap()
}

fn spawn_plan(plan: &Path, config: &Path, flags: Option<&Path>) -> std::process::Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "app::tests::fetch_coalesce_tests::process_tests::independent_fetch_caller",
            "--nocapture",
        ])
        .env("CUBE_FETCH_TEST_PLAN", plan)
        .env("JJ_CONFIG", config);
    if let Some(flags) = flags {
        command.env("CUBE_FETCH_COALESCING_FLAGS", flags);
    }
    command.process_group(0).spawn().unwrap()
}

#[test]
fn interrupted_fetch_process_releases_leadership_and_next_request_is_fresh() {
    let store = Store::new(2);
    store.remote_main_after_setup();
    let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));
    let mut first = spawn_fetch(&store, 0, true, Some((&fetched, &gate)));
    wait_for("real leader fetch", || fetched.exists());
    let head = store.advance_upstream("after-interruption");
    let mut waiter = spawn_fetch(&store, 1, true, None);
    wait_for("waiter registration", || {
        requested_fetches(&store.fetch_invocation(0)) == 2
    });
    first.kill().unwrap();
    assert!(!first.wait().unwrap().success());
    assert!(waiter.wait().unwrap().success());
    assert_eq!(store.remote_main(1), head);
    let newest = store.advance_upstream("subsequent-request");
    assert!(spawn_fetch(&store, 1, true, None).wait().unwrap().success());
    assert_eq!(store.remote_main(1), newest);
}

#[test]
fn inherited_configurations_fetch_each_requested_remote() {
    let store = Store::new(3);
    store.remote_main_after_setup();
    let other = Store::new(1);
    let other_head = other.advance_upstream("other-remote");
    JjRepo::run(
        &store.workspaces[0],
        &["git", "remote", "add", "other", other.upstream.to_str().unwrap()],
    );
    let config = store.marker("other.toml");
    let mut config_value: toml::Table = toml::from_str(&std::fs::read_to_string(&store.config).unwrap()).unwrap();
    let git = config_value
        .entry("git")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .unwrap();
    git.insert(
        "fetch".into(),
        toml::Value::Array(vec![toml::Value::String("other".into())]),
    );
    std::fs::write(&config, toml::to_string(&config_value).unwrap()).unwrap();
    let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));
    let mut first = spawn_fetch(&store, 0, true, Some((&fetched, &gate)));
    wait_for("origin leader", || fetched.exists());
    let head = store.advance_upstream("origin-new");
    let mut origin = spawn_fetch(&store, 1, true, None);
    // Build the second process plan with its own inherited configuration.
    let plan = store.marker("other-plan.json");
    std::fs::write(
        &plan,
        serde_json::to_vec(&serde_json::json!({
            "workspace": store.workspaces[2], "binary": store.binary, "config": config,
            "trace": store.trace_dir().join("other"), "enabled": true,
            "head": store.marker("other-head"), "revision": "main@other"
        }))
        .unwrap(),
    )
    .unwrap();
    let mut second = spawn_plan(&plan, &config, None);
    assert!(
        second.wait().unwrap().success(),
        "distinct config must fetch without waiting for origin"
    );
    assert_eq!(std::fs::read_to_string(store.marker("other-head")).unwrap(), other_head);
    wait_for("origin waiter", || requested_fetches(&store.fetch_invocation(0)) == 2);
    std::fs::write(gate, "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(origin.wait().unwrap().success());
    assert_eq!(store.remote_main(1), head);
}

#[test]
fn running_worker_observes_runtime_switch_between_cube_calls() {
    let store = Store::new(1);
    let flags = store.marker("flags.toml");
    std::fs::write(&flags, "cube_fetch_coalescing = true").unwrap();
    let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));
    let plan = store.marker("runtime-plan.json");
    std::fs::write(
        &plan,
        serde_json::to_vec(&serde_json::json!({
            "workspace": store.workspaces[0], "binary": store.binary, "config": store.config,
            "trace": store.trace_dir().join("runtime"), "runtime": true,
            "head": store.marker("runtime-head"), "marker": fetched, "gate": gate
        }))
        .unwrap(),
    )
    .unwrap();
    let mut worker = spawn_plan(&plan, &store.config, Some(&flags));
    wait_for("first Cube fetch", || fetched.exists());
    assert_eq!(requested_fetches(&store.fetch_invocation(0)), 1);
    let replacement = store.marker("flags.tmp");
    std::fs::write(&replacement, "cube_fetch_coalescing = false").unwrap();
    std::fs::rename(replacement, &flags).unwrap();
    std::fs::write(gate, "").unwrap();
    assert!(worker.wait().unwrap().success());
    assert_eq!(
        requested_fetches(&store.fetch_invocation(0)),
        1,
        "second call bypassed coordination"
    );
    assert_eq!(work_in(&store.trace_dir()).git_fetches, 2);
}

#[test]
fn killed_process_during_git_transport_is_recovered_by_waiter() {
    let store = Store::new(2);
    store.remote_main_after_setup();
    let head = store.advance_upstream("transport-interruption");
    let started = store.marker("transport-started");
    let release = store.marker("transport-release");
    let transport = store.marker("upload-pack");
    std::fs::write(
        &transport,
        format!(
            "#!/bin/sh\ntouch {}\nwhile [ ! -f {} ]; do sleep 0.01; done\nexec git-upload-pack \"$@\"\n",
            shlex::try_quote(started.to_str().unwrap()).unwrap(),
            shlex::try_quote(release.to_str().unwrap()).unwrap(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&transport, std::fs::Permissions::from_mode(0o755)).unwrap();
    let repo = crate::lock::shared_repo_dir(&store.workspaces[0]).unwrap();
    git(
        store.dir.path(),
        &[
            "config",
            "-f",
            repo.join("store/git/config").to_str().unwrap(),
            "remote.origin.uploadpack",
            transport.to_str().unwrap(),
        ],
    );
    let mut first = spawn_fetch(&store, 0, true, None);
    wait_for("git transport to start", || started.exists());
    let mut waiter = spawn_fetch(&store, 1, true, None);
    wait_for("waiter registration", || {
        requested_fetches(&store.fetch_invocation(0)) == 2
    });
    process_runner::kill_process_group(first.id());
    assert!(!first.wait().unwrap().success());
    std::fs::write(release, "").unwrap();
    assert!(waiter.wait().unwrap().success());
    assert_eq!(store.remote_main(1), head);
    let newest = store.advance_upstream("after-transport-recovery");
    assert!(spawn_fetch(&store, 1, true, None).wait().unwrap().success());
    assert_eq!(store.remote_main(1), newest);
}

#[test]
fn metadata_loss_during_real_fetch_does_not_share_stale_success() {
    for corrupt in [false, true] {
        let store = Store::new(2);
        store.remote_main_after_setup();
        let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));
        let mut first = spawn_fetch(&store, 0, true, Some((&fetched, &gate)));
        wait_for("leader fetched old head", || fetched.exists());
        let repo = crate::lock::shared_repo_dir(&store.workspaces[0]).unwrap();
        let state = std::fs::read_dir(repo.join("cube-fetch-coalesce"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("state.json");
        if corrupt {
            std::fs::write(&state, "corrupt").unwrap();
        } else {
            std::fs::remove_file(&state).unwrap();
        }
        let head = store.advance_upstream("after-metadata-loss");
        let mut waiter = spawn_fetch(&store, 1, true, None);
        wait_for("new generation registration", || {
            requested_fetches(&store.fetch_invocation(0)) == 1
        });
        std::fs::write(gate, "").unwrap();
        assert!(first.wait().unwrap().success());
        assert!(waiter.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(store.marker("head-1")).unwrap(), head);
        let newest = store.advance_upstream("after-recovery");
        assert!(spawn_fetch(&store, 1, true, None).wait().unwrap().success());
        assert_eq!(store.remote_main(1), newest);
    }
}
