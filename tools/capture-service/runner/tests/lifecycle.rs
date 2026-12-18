use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use capture_protocol::plan::CapturePlan;
use capture_runner::command::{Commands, Spec};
use capture_runner::ownership::{
    DEADLINE_GRACE_MS, Identity, Journal, Lease, Liveness, Phase, Record, liveness, now_ms,
};
use capture_runner::{Host, cleanup, execute, run, watchdog};
use workspace_procs::{Signal, SystemWorkspaceProcessTable, WorkspaceProcessTable};
use workspace_procs_testing::{StaticProcessTable, fake_process};

// Successful-effect fixtures use a safety bound, not a scheduling deadline.
// Deadline tests below explicitly expire a record after observing readiness.
fn record(j: &Journal) -> Record {
    Record {
        version: 1,
        owner: "capture/test-job".into(),
        repo: "mono".into(),
        revision: "a".repeat(40),
        pool: j.root.join("pool"),
        runtime: j.root.join("runtime"),
        output: j.root.join("output"),
        lease_requested: false,
        lease: None,
        overlay_applied: false,
        output_roots: vec![],
        processes: vec![],
        reused_pids: vec![],
        supervisor: Identity::from(&SystemWorkspaceProcessTable.snapshot(std::process::id() as i32).unwrap()),
        launchd_labels: vec![],
        bundles: vec![],
        deadline_ms: now_ms() + 240_000,
        phase_deadline_ms: now_ms() + 240_000,
        heartbeat_ms: now_ms(),
        cleanup_deadline_ms: None,
        cleanup_retries: 0,
        phase: Phase::Preparing,
        pending: String::new(),
        cleanup_progress: vec![],
        failure: None,
        cleanup_failure: None,
        command_sequence: 0,
        bounds: Default::default(),
        timeline: Vec::new(),
    }
}

fn plan() -> CapturePlan {
    CapturePlan::decode(br#"{
      "version":1,"build":{"targets":["//app:app"],"artifacts":{"app":{"target":"//app:app","kind":"app_bundle","path":"App.app"}}},
      "states":[{"name":"default","app":{"executable":{"kind":"path","root":"artifacts","path":"app/App.app/Contents/MacOS/app"},"cwd":"."},"capture":{"mode":"app_produced"},"output_png":"default.png","timeout_ms":120000}]
    }"#).unwrap()
}

#[test]
fn boss_profile_uses_a_valid_app_produced_plan() {
    let plan = CapturePlan::decode(&fs::read(env!("BOSS_PROFILE")).unwrap()).unwrap();
    assert!(
        plan.states
            .iter()
            .all(|state| matches!(state.capture, capture_protocol::plan::Capture::AppProduced))
    );
    assert!(plan.states.iter().all(|state| state.app.argv.iter().any(|arg| matches!(arg,
        capture_protocol::plan::Argument::Path { root: capture_protocol::plan::Root::Output, path } if path == &state.output_png))));
}

#[derive(Default)]
struct Machine {
    leases: Vec<Lease>,
    running: bool,
    registered: bool,
    released: usize,
    acquired: usize,
    crash: Option<&'static str>,
    setup_failure: bool,
    unregister_failure: bool,
    hanging_cleanup: bool,
    hanging_capture: bool,
    events: Vec<&'static str>,
}

impl Machine {
    fn point(&mut self, j: &Journal, r: &Record, name: &'static str) {
        assert_eq!(j.load().unwrap().pending, r.pending, "effect without durable intent");
        self.events.push(name);
        if self.crash == Some(name) {
            panic!("injected crash: {name}");
        }
    }
}

impl Host for Machine {
    fn leases(&mut self, j: &Journal, r: &mut Record) -> Result<Vec<Lease>> {
        self.point(j, r, "list");
        if self.hanging_cleanup {
            let running = commands().start(j, r, Spec::new("/bin/sh", &j.root, &["-c", HANG]))?;
            wait_until(|| !hung_pids(&j.root).is_empty());
            let deadline = now_ms();
            r.cleanup_deadline_ms = Some(deadline);
            j.save(r)?;
            running.output(j, r, deadline)?;
            bail!("hanging command unexpectedly exited");
        }
        Ok(self.leases.clone())
    }
    fn acquire(&mut self, j: &Journal, r: &mut Record) -> Result<Lease> {
        self.point(j, r, "before-acquire");
        assert!(r.lease_requested);
        self.acquired += 1;
        let lease = Lease {
            id: "exact-lease".into(),
            workspace: j.root.join("pool/workspaces/one"),
        };
        self.leases.push(lease.clone());
        self.point(j, r, "lost-lease-reply");
        if self.setup_failure {
            self.leases.clear();
            bail!("Cube setup failed and released lease");
        }
        Ok(lease)
    }
    fn position(&mut self, j: &Journal, r: &mut Record) -> Result<()> {
        self.point(j, r, "position");
        ensure!(r.lease.is_some());
        Ok(())
    }
    fn build(&mut self, j: &Journal, r: &mut Record, _: &CapturePlan) -> Result<()> {
        self.point(j, r, "before-build");
        r.bundles.push(r.runtime.join("App.app"));
        j.before(r, "stage bundle")?;
        fs::create_dir_all(&r.bundles[0])?;
        self.point(j, r, "after-stage");
        Ok(())
    }
    fn capture(&mut self, j: &Journal, r: &mut Record, _: &CapturePlan) -> Result<()> {
        self.point(j, r, "before-launch");
        if self.hanging_capture {
            let running = commands().start(j, r, Spec::new("/bin/sh", &j.root, &["-c", HANG]))?;
            wait_until(|| !hung_pids(&j.root).is_empty());
            let now = now_ms();
            r.phase_deadline_ms = now;
            r.heartbeat_ms = now;
            j.save(r)?;
            let mut watchdog_host = Machine::default();
            assert!(!watchdog::tick_at(&mut watchdog_host, j, 30_000, now)?);
            assert!(watchdog_host.events.is_empty(), "watchdog took over a live supervisor");
            running.output(j, r, now)?;
            bail!("hanging capture unexpectedly exited");
        }
        self.running = true;
        self.registered = true;
        self.point(j, r, "after-launch");
        self.running = false;
        Ok(())
    }
    fn stop(&mut self, j: &Journal, r: &mut Record) -> Result<()> {
        self.point(j, r, "before-stop");
        self.running = false;
        self.point(j, r, "after-stop");
        Ok(())
    }
    fn unregister(&mut self, j: &Journal, r: &mut Record, _: &Path) -> Result<()> {
        assert!(!self.running);
        self.point(j, r, "before-unregister");
        if self.unregister_failure {
            bail!("LaunchServices readback failed");
        }
        self.registered = false;
        self.point(j, r, "after-unregister");
        Ok(())
    }
    fn remove_runtime(&mut self, r: &Record) -> Result<()> {
        assert!(!self.registered);
        if r.runtime.exists() {
            fs::remove_dir_all(&r.runtime)?;
        }
        if self.crash == Some("after-remove") {
            panic!("crash after remove");
        }
        Ok(())
    }
    fn release(&mut self, j: &Journal, r: &mut Record, l: &Lease) -> Result<()> {
        assert!(!self.running && !self.registered && !r.runtime.exists());
        self.point(j, r, "before-release");
        self.leases.retain(|lease| lease != l);
        self.released += 1;
        self.point(j, r, "lost-release-reply");
        Ok(())
    }
    fn verify(&mut self, j: &Journal, r: &mut Record) -> Result<()> {
        self.point(j, r, "verify");
        ensure!(self.leases.is_empty() && !self.running && !self.registered && !r.runtime.exists());
        Ok(())
    }
}

#[test]
fn restart_at_each_external_ownership_boundary_reconciles_without_reacquiring() {
    for point in [
        "list",
        "before-acquire",
        "lost-lease-reply",
        "position",
        "before-build",
        "after-stage",
        "before-launch",
        "after-launch",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path()).unwrap();
        let mut r = record(&j);
        j.save(&r).unwrap();
        let mut host = Machine {
            crash: Some(point),
            ..Default::default()
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(&mut host, &j, &mut r, &plan())));
        assert!(result.is_err(), "fault not reached: {point}");
        let acquired = host.acquired;
        host.crash = None;
        cleanup::cleanup(&mut host, &j, &mut j.load().unwrap()).unwrap();
        assert_eq!(j.load().unwrap().phase, Phase::Complete);
        assert_eq!(host.acquired, acquired);
        assert!(host.leases.is_empty() && !host.running && !host.registered);
    }
}

#[test]
fn cleanup_restarts_after_each_effect_including_lost_release_reply() {
    for point in [
        "before-stop",
        "after-stop",
        "before-unregister",
        "after-unregister",
        "after-remove",
        "before-release",
        "lost-release-reply",
        "verify",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path()).unwrap();
        let mut r = record(&j);
        j.save(&r).unwrap();
        let mut host = Machine::default();
        execute(&mut host, &j, &mut r, &plan()).unwrap();
        host.crash = Some(point);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cleanup::cleanup(&mut host, &j, &mut r)));
        assert!(result.is_err(), "fault not reached: {point}");
        host.crash = None;
        cleanup::cleanup(&mut host, &j, &mut j.load().unwrap()).unwrap();
        assert_eq!(host.released, 1, "release must not repeat after an absent lease");
        assert_eq!(j.load().unwrap().phase, Phase::Complete);
    }
}

#[test]
fn cube_setup_failure_cleans_without_inventing_a_lease() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    j.save(&r).unwrap();
    let mut host = Machine {
        setup_failure: true,
        ..Default::default()
    };
    assert!(run(&mut host, &j, &mut r, &plan()).is_err());
    assert_eq!(r.phase, Phase::Complete);
    assert!(r.failure.unwrap().contains("setup failed"));
    assert_eq!(host.released, 0);
}

#[test]
fn failed_unregister_preserves_bundle_lease_and_original_error() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    j.save(&r).unwrap();
    let mut host = Machine {
        unregister_failure: true,
        ..Default::default()
    };
    execute(&mut host, &j, &mut r, &plan()).unwrap();
    r.failure = Some("capture failed".into());
    assert!(cleanup::cleanup(&mut host, &j, &mut r).is_err());
    assert_eq!(r.phase, Phase::Quarantined);
    assert_eq!(r.failure.as_deref(), Some("capture failed"));
    assert!(r.cleanup_failure.unwrap().contains("readback failed"));
    assert!(r.bundles[0].exists());
    assert_eq!(host.released, 0);
}

#[test]
fn ownership_lock_and_durable_replacement_survive_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let lock = j.lock().unwrap();
    assert!(j.lock().is_err());
    let mut r = record(&j);
    j.save(&r).unwrap();
    r.pending = "next effect".into();
    j.save(&r).unwrap();
    assert_eq!(
        Journal::open(tmp.path()).unwrap().load().unwrap().pending,
        "next effect"
    );
    drop(lock);
    assert!(j.lock().is_ok());
}

#[test]
fn deadline_is_absolute_even_with_fresh_heartbeats() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    r.deadline_ms = 100;
    r.phase_deadline_ms = 200;
    r.heartbeat_ms = 101;
    assert!(r.expired(101, 30_000, 0));
    assert!(!r.expired(101, 30_000, 10), "a live supervisor gets the grace margin");
    assert!(r.expired(110, 30_000, 10));
    r.deadline_ms = 1000;
    r.phase_deadline_ms = 500;
    assert!(r.expired(501, 30_000, 0));
    assert!(r.expired(200, 50, 10_000), "a stale heartbeat gets no deadline grace");
}

#[test]
fn reused_pid_is_never_signalled() {
    let mut process = fake_process(12, 1, "unrelated", Some("/outside"));
    process.start_micros = 200;
    let table = StaticProcessTable::new(vec![process], 999);
    let stale = Identity {
        pid: 12,
        start_micros: u64::MAX,
    };
    assert_eq!(liveness(&table, &stale).unwrap(), Liveness::Reused);
    watchdog::stop_identity(&table, &stale).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    r.processes.push(stale.clone());
    r.prune_exited(&table);
    assert!(r.processes.is_empty());
    assert_eq!(r.reused_pids, vec![stale]);
    assert!(table.signals().is_empty());

    // An identity from before this boot has simply exited.
    let ancient = Identity {
        pid: 12,
        start_micros: 100,
    };
    assert_eq!(liveness(&table, &ancient).unwrap(), Liveness::Exited);
}

#[test]
fn a_process_working_in_the_output_directory_is_owned() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let r = record(&j);
    let helper = fake_process(13, 1, "helper", r.output.to_str());
    let table = StaticProcessTable::new(vec![helper], 999);
    assert!(
        workspace_procs::reap(&table, &r.scope(), Duration::ZERO)
            .unwrap()
            .is_clean()
    );
    assert!(!table.is_alive(13));
}

#[test]
fn reparented_and_moved_children_are_fenced_and_escalated() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    let moved = fake_process(12, 1, "app", Some("/moved"));
    let reparented = fake_process(13, 1, "fixture", r.runtime.to_str());
    let unrelated = fake_process(14, 1, "app", Some("/unrelated"));
    r.processes.push(Identity::from(&moved));
    let table = StaticProcessTable::new(vec![moved, reparented, unrelated], 999);
    table.ignore_term(12);
    let report = workspace_procs::reap(&table, &r.scope(), Duration::ZERO).unwrap();
    assert!(report.is_clean());
    assert!(table.signals().contains(&(12, Signal::Term)));
    assert!(table.signals().contains(&(12, Signal::Kill)));
    assert!(!table.is_alive(13));
    assert!(table.is_alive(14));
}

#[test]
fn registration_parser_keeps_distinct_paths_and_strips_only_hex_unit_suffix() {
    let paths = cleanup::registration_paths(
        "path: /private/job/Boss.app (0xabc)\npath: /other/Boss.app\npath: /a (draft)/Boss.app\n",
    );
    assert!(paths.contains(Path::new("/private/job/Boss.app")));
    assert!(paths.contains(Path::new("/other/Boss.app")));
    assert!(paths.contains(Path::new("/a (draft)/Boss.app")));
}

#[test]
fn symlink_escape_is_refused_before_capture() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), tmp.path().join("escape")).unwrap();
    assert!(capture_runner::build::confined(tmp.path(), "escape/image.png").is_err());
    assert!(capture_runner::build::confined(tmp.path(), "../image.png").is_err());
}

#[test]
fn real_gated_command_runs_only_after_identity_is_durable_and_hang_is_reaped() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    j.save(&r).unwrap();
    let commands = commands();
    let output = commands
        .run(
            &j,
            &mut r,
            Spec::new("/bin/sh", tmp.path(), &["-c", "printf ready"]),
            now_ms() + 120_000,
        )
        .unwrap();
    assert_eq!(output, "ready");
    assert!(j.load().unwrap().processes.is_empty(), "exited identities are dropped");
    // The child itself checks the journal before publishing readiness, so a
    // permit written before ownership is durable cannot pass unnoticed.
    let body = format!(r#"grep -q '"pid": '$$, ownership.json || exit 42; {HANG}"#);
    let running = commands
        .start(&j, &mut r, Spec::new("/bin/sh", tmp.path(), &["-c", &body]))
        .unwrap();
    wait_until(|| !hung_pids(tmp.path()).is_empty());
    let durable = j.load().unwrap();
    assert!(
        durable
            .processes
            .iter()
            .any(|identity| identity.pid == running.id() as i32)
    );
    let result = running.output(&j, &mut r, now_ms());
    assert!(result.unwrap_err().to_string().contains("deadline"));
    assert_hung_processes_gone(tmp.path());
}

fn commands() -> Commands {
    Commands {
        helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
    }
}

/// Ignores TERM, and records its own PID in its working directory.
const HANG: &str = "trap '' TERM; echo $$ >> hung.pids; while :; do sleep 1; done";

fn hung_pids(directory: &Path) -> Vec<i32> {
    fs::read_to_string(directory.join("hung.pids"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.parse().ok())
        .collect()
}

fn assert_hung_processes_gone(directory: &Path) {
    let pids = hung_pids(directory);
    assert!(!pids.is_empty(), "hanging command never ran");
    for pid in pids {
        assert!(
            SystemWorkspaceProcessTable.snapshot(pid).is_err(),
            "pid {pid} still running"
        );
    }
}

/// A job whose cleanup hangs in Cube, with `tools.json` for the watchdog.
fn hanging_cleanup_job(root: &Path, cleanup_ms: u64) -> (Journal, Record, PathBuf) {
    let j = Journal::open(root.join("job")).unwrap();
    let cube = root.join("cube-fixture");
    script(&cube, HANG);
    fs::write(
        j.root.join("tools.json"),
        serde_json::to_vec(&serde_json::json!({ "cube": cube, "bazel": "/bin/false", "jj": "/bin/false" })).unwrap(),
    )
    .unwrap();
    let mut r = record(&j);
    r.lease_requested = true;
    r.phase = Phase::Cleaning;
    r.cleanup_deadline_ms = Some(now_ms() + cleanup_ms);
    j.save(&r).unwrap();
    (j, r, cube)
}

#[test]
fn hanging_cleanup_command_is_terminated_before_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    r.lease_requested = true;
    j.save(&r).unwrap();
    let mut host = Machine {
        hanging_cleanup: true,
        ..Default::default()
    };
    let error = cleanup::cleanup(&mut host, &j, &mut r).unwrap_err();
    assert!(error.to_string().contains("absolute deadline"), "{error:#}");
    let quarantined = j.load().unwrap();
    assert_eq!(quarantined.phase, Phase::Quarantined);
    assert!(quarantined.cleanup_failure.unwrap().contains("absolute deadline"));
    assert_hung_processes_gone(&j.root);
}

#[test]
fn native_host_hanging_cleanup_command_is_terminated_before_quarantine() {
    let tmp = tempfile::tempdir().unwrap();
    // The deadline is absolute and generous: the command records its pid
    // immediately, and the test waits on that marker before the deadline.
    let (j, mut r, cube) = hanging_cleanup_job(tmp.path(), 8_000);
    let mut host = capture_runner::NativeHost {
        commands: Commands {
            helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
        },
        cube,
        bazel: "/bin/false".into(),
        jj: "/bin/false".into(),
        lsregister: "/bin/false".into(),
        bundle_tools: Default::default(),
        window: None,
    };
    let error = cleanup::cleanup(&mut host, &j, &mut r).unwrap_err();
    assert!(error.to_string().contains("deadline"), "{error:#}");
    assert_eq!(j.load().unwrap().phase, Phase::Quarantined);
    assert_hung_processes_gone(&j.root);
}

#[test]
fn expired_cleanup_of_a_killed_supervisor_reaps_its_hanging_command() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let (j, mut r, _) = hanging_cleanup_job(tmp.path(), 240_000);
    r.supervisor = dead_supervisor();
    r.cleanup_retries = watchdog::MAX_CLEANUP_RETRIES;
    j.save(&r).unwrap();
    let watch = || {
        Command::new(fs::canonicalize(env!("RUNNER_BIN")).unwrap())
            .arg("watch")
            .arg("--job")
            .arg(&j.root)
            .spawn()
            .unwrap()
    };
    let mut first = watch();
    wait_until(|| !hung_pids(&j.root).is_empty());
    first.kill().unwrap();
    first.wait().unwrap();
    // The started command and its durable identity now belong to the dead
    // watchdog. Expire that persisted attempt without racing subprocess startup.
    let mut abandoned = j.load().unwrap();
    abandoned.cleanup_deadline_ms = Some(now_ms() - 1);
    j.save(&abandoned).unwrap();
    assert!(SystemWorkspaceProcessTable.snapshot(hung_pids(&j.root)[0]).is_ok());
    assert!(watch().wait().unwrap().success());
    assert_eq!(j.load().unwrap().phase, Phase::Quarantined);
    assert_hung_processes_gone(&j.root);
}

fn wait_until(mut done: impl FnMut() -> bool) {
    let bound = std::time::Instant::now() + Duration::from_secs(120);
    while !done() {
        assert!(std::time::Instant::now() < bound, "condition never held");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn watch_host_survives_job_creation_and_partial_jobs() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    // A creator that died before publishing, a stray file, and two broken jobs.
    fs::create_dir_all(root.join("staging/died")).unwrap();
    let cube = root.join("cube-fixture");
    script(&cube, r#"printf '{"workspaces":[]}'"#);
    fs::create_dir_all(root.join("jobs/empty")).unwrap();
    fs::write(root.join("jobs/stray"), "not a job").unwrap();
    let no_tools = Journal::open(root.join("jobs/no-tools")).unwrap();
    no_tools.save(&record(&no_tools)).unwrap();
    let mut watcher = Command::new(fs::canonicalize(env!("RUNNER_BIN")).unwrap())
        .arg("watch-host")
        .arg("--service-root")
        .arg(&root)
        .spawn()
        .unwrap();
    let publish = |job: &str, expired: bool| {
        Journal::publish(&root, job, |staging, final_root| {
            // Stay half-created across a watchdog pass.
            std::thread::sleep(Duration::from_millis(1200));
            fs::write(
                staging.join("tools.json"),
                serde_json::to_vec(&serde_json::json!({ "cube": cube, "bazel": "/bin/false", "jj": "/bin/false" }))?,
            )?;
            let mut r = record(&Journal {
                root: final_root.into(),
            });
            if expired {
                r.deadline_ms = 0;
                r.supervisor = Identity {
                    pid: i32::MAX - 1,
                    start_micros: 1,
                };
            }
            Ok(r)
        })
        .unwrap()
    };
    let (healthy, lock, _) = publish("healthy", false);
    let (expired, expired_lock, _) = publish("expired", true);
    drop(expired_lock);
    wait_until(|| expired.load().unwrap().phase == Phase::Complete);
    assert!(watcher.try_wait().unwrap().is_none(), "watch-host exited");
    assert!(!healthy.root.join("quarantine.json").exists());
    assert_eq!(healthy.load().unwrap().phase, Phase::Preparing);
    watcher.kill().unwrap();
    watcher.wait().unwrap();
    drop(lock);
}

#[test]
fn quarantine_marker_stops_forward_effects() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    j.save(&r).unwrap();
    fs::write(j.root.join("quarantine.json"), "\"unverified\"").unwrap();
    let mut host = Machine::default();
    assert!(execute(&mut host, &j, &mut r, &plan()).is_err());
    assert!(host.events.is_empty());
}

#[test]
fn independent_watchdog_kills_wedged_supervisor_and_reconciles_after_restart() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    for crashed in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path()).unwrap();
        let mut r = record(&j);
        let cube = tmp.path().join("cube-fixture");
        fs::write(&cube, "#!/bin/sh\nprintf '%s' '{\"workspaces\":[]}'\n").unwrap();
        fs::set_permissions(&cube, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            j.root.join("tools.json"),
            serde_json::to_vec(&serde_json::json!({
                "cube": cube, "bazel": "/bin/false", "jj": "/bin/false"
            }))
            .unwrap(),
        )
        .unwrap();
        // `exec` keeps the supervisor a single process: the identity (pid and
        // start time) survives execve, and nothing is orphaned when it is killed.
        let mut supervisor = Command::new("/bin/sh")
            .args(["-c", "echo ready > supervisor.ready; exec sleep 300"])
            .current_dir(&j.root)
            .spawn()
            .unwrap();
        wait_until(|| j.root.join("supervisor.ready").exists());
        r.supervisor = Identity::from(&SystemWorkspaceProcessTable.snapshot(supervisor.id() as i32).unwrap());
        r.deadline_ms = now_ms() - DEADLINE_GRACE_MS + 100;
        fs::create_dir_all(&r.runtime).unwrap();
        j.save(&r).unwrap();
        if crashed {
            supervisor.kill().unwrap();
            supervisor.wait().unwrap();
        }
        let mut watcher = Command::new(fs::canonicalize(env!("RUNNER_BIN")).unwrap())
            .arg("watch")
            .arg("--job")
            .arg(&j.root)
            .spawn()
            .unwrap();
        let bound = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(status) = watcher.try_wait().unwrap() {
                assert!(status.success(), "watchdog failed: {status}");
                break;
            }
            if std::time::Instant::now() >= bound {
                watcher.kill().unwrap();
                watcher.wait().unwrap();
                supervisor.kill().ok();
                supervisor.wait().ok();
                panic!("watchdog did not finish");
            }
            // Reap the dead supervisor, including on Darwin where zombies may
            // remain visible until their real parent collects them.
            supervisor.try_wait().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(j.load().unwrap().phase, Phase::Complete);
        assert!(!r.runtime.exists());
        assert!(supervisor.try_wait().unwrap().is_some());
    }
}

#[test]
fn missing_launch_permit_cannot_execute_even_with_a_valid_command_spec() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("effect");
    let path = tmp.path().join("command.json");
    let spec = Spec::new("/usr/bin/touch", tmp.path(), &[marker.to_str().unwrap()]);
    fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let mut child = Command::new(fs::canonicalize(env!("RUNNER_BIN")).unwrap())
        .arg("exec-owned")
        .arg(&path)
        .arg(std::process::id().to_string())
        .spawn()
        .unwrap();
    wait_until(|| path.with_extension("waiting").exists());
    assert!(child.try_wait().unwrap().is_none());
    assert!(!marker.exists());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn gated_command_exits_without_effects_when_its_supervisor_dies_before_permitting() {
    use std::process::{Command, Stdio};
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("effect");
    let spec_path = tmp.path().join("command.json");
    let spec = Spec::new("/usr/bin/touch", tmp.path(), &[marker.to_str().unwrap()]);
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let parent = tmp.path().join("supervisor");
    script(
        &parent,
        &format!(
            "'{}' exec-owned '{}' \"$$\" &\nwait",
            commands().helper.display(),
            spec_path.display()
        ),
    );
    let mut supervisor = Command::new(&parent)
        .current_dir(tmp.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until(|| spec_path.with_extension("waiting").exists());
    assert!(!marker.exists());
    supervisor.kill().unwrap();
    // The child inherits these pipes. EOF proves it exited after reparenting,
    // rather than waiting forever for the now-impossible durable permit.
    let output = supervisor.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("supervisor exited before launch permit"), "{stderr}");
    assert!(!marker.exists());
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

struct Tools {
    cube: PathBuf,
    bazel: PathBuf,
    jj: PathBuf,
    output_base: PathBuf,
}

/// Cube, jj and Bazel stand-ins whose one built executable runs `app_body`.
fn fake_tools(root: &Path, app_body: &str) -> Tools {
    let output_base = root.join("bazel-output");
    fs::create_dir(&output_base).unwrap();
    let cube = root.join("cube");
    script(
        &cube,
        r#"
test -z "${CAPTURE_TEST_SENTINEL_SECRET+x}"
test -z "${BOSS_SOCKET_PATH+x}"
test "$HOME" = "${CUBE_DATA_DIR%/*}/home"
test "$1" = workspace
case "$2" in
lease)
  test "$4" = --task
  test "$6" = --release-on-setup-failure
  test "$7" = --json
  printf '{"workspace":{"lease_id":"exact-lease","workspace_path":"%s/workspaces/one"}}' "$CUBE_DATA_DIR"
  touch "$CUBE_DATA_DIR/leased" ;;
list)
  if test -f "$CUBE_DATA_DIR/leased"; then
    printf '{"workspaces":[{"task":"capture/test-job","lease_id":"exact-lease","workspace_path":"%s/workspaces/one"}]}' "$CUBE_DATA_DIR"
  else printf '{"workspaces":[]}'; fi ;;
goto) test "$3" = --workspace; test "$5" = --revision; printf '{}' ;;
heartbeat) test "$3" = --lease; test "$4" = exact-lease; printf '{}' ;;
release)
  test "$3" = --lease; test "$4" = exact-lease; test "$5" = --force-reset
  rm "$CUBE_DATA_DIR/leased"
  printf '{"workspace":{"lease_id":null},"reset_failed":false,"preserved_unpushed_work":false,"processes":{"error":null,"survivors":[],"unknown_cwd":[]}}' ;;
*) exit 40 ;;
esac
"#,
    );
    let jj = root.join("jj");
    script(&jj, "case \"$1\" in log) printf pinned ;; diff) ;; *) exit 41 ;; esac");
    let app = root.join("capture");
    script(&app, app_body);
    let bazel = root.join("bazel");
    // Paths are generated by tempfile, and passed as single-quoted literals.
    script(
        &bazel,
        &format!(
            r#"
test -z "${{CAPTURE_TEST_SENTINEL_SECRET+x}}"
test -z "${{BOSS_SOCKET_PATH+x}}"
test -z "${{CUBE_DATA_DIR+x}}"
case "$HOME" in */job/home) ;; *) exit 45 ;; esac
case "$1" in
info) test "$2" = output_base; printf '%s' '{}' ;;
build)
  case "$*" in *clean*|*local-fallback*|*remote_accept_cached*) exit 43 ;; esac ;;
cquery) test "$3" = --output=files; printf '%s' '{}' ;;
*) exit 44 ;;
esac
"#,
            output_base.display(),
            app.display()
        ),
    );
    Tools {
        cube,
        bazel,
        jj,
        output_base,
    }
}

const CAPTURE_APP: &str = r#"
test "$BOSS_ENGINE_AUTOSTART" = 0
test -z "${BOSS_EVENTS_SOCKET+x}"
test -d "$HOME"
test -d "$TMPDIR"
case "$BOSS_SOCKET_PATH" in */runtime/capture.sock) ;; *) exit 42 ;; esac
printf '\211PNG\r\n\032\n\000\000\000\015IHDR\000\000\000\001\000\000\000\001' > "$1"
"#;

#[test]
fn native_adapter_uses_owned_cube_json_cached_build_and_isolated_capture() {
    assert!(std::env::var_os("CAPTURE_TEST_SENTINEL_SECRET").is_some());
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path().join("job")).unwrap();
    let mut r = record(&j);
    fs::create_dir_all(r.pool.join("workspaces/one")).unwrap();
    let Tools {
        cube,
        bazel,
        jj,
        output_base,
    } = fake_tools(tmp.path(), CAPTURE_APP);
    let mut plan = plan();
    plan.build.artifacts.get_mut("app").unwrap().kind = capture_protocol::plan::ArtifactKind::Executable;
    plan.build.artifacts.get_mut("app").unwrap().path = "capture".into();
    plan.states[0].app.executable = capture_protocol::plan::Argument::Path {
        root: capture_protocol::plan::Root::Artifacts,
        path: "app/capture".into(),
    };
    plan.states[0].app.argv.push(capture_protocol::plan::Argument::Path {
        root: capture_protocol::plan::Root::Output,
        path: "default.png".into(),
    });
    let mut host = capture_runner::NativeHost {
        commands: Commands {
            helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
        },
        cube,
        bazel,
        jj,
        lsregister: "/bin/false".into(),
        bundle_tools: Default::default(),
        window: None,
    };
    j.save(&r).unwrap();
    run(&mut host, &j, &mut r, &plan).unwrap();
    assert_eq!(r.phase, Phase::Complete);
    assert!(r.output.join("default.png").exists());
    assert!(!r.runtime.exists());
    assert!(!r.pool.join("leased").exists());
    assert!(output_base.exists(), "Bazel output base must be retained");
}

/// The supervisor reports an expired state and cleans up during the watchdog's
/// grace margin. Observe child readiness, then evaluate the exact expiry instant
/// so host scheduling cannot consume that margin before the watchdog checks it.
#[test]
fn state_timeout_is_reported_by_a_supervisor_its_watchdog_leaves_alive() {
    let tmp = tempfile::tempdir().unwrap();
    let journal = Journal::open(tmp.path()).unwrap();
    let mut record = record(&journal);
    journal.save(&record).unwrap();
    let mut host = Machine {
        hanging_capture: true,
        ..Default::default()
    };
    let error = run(&mut host, &journal, &mut record, &plan()).unwrap_err();
    assert!(error.to_string().contains("exceeded absolute deadline"), "{error:#}");
    let record = journal.load().unwrap();
    assert_eq!(record.phase, Phase::Complete);
    assert!(record.failure.unwrap().contains("exceeded absolute deadline"));
    assert!(!journal.root.join("quarantine.json").exists());
    assert_hung_processes_gone(&journal.root);
}

/// The real `run-once` binary, NativeHost deadline wiring and its own watchdog
/// act on the same state deadline. The deadline is generous so process startup
/// cannot consume it before the app records its pid.
#[test]
fn run_once_reports_state_timeout_through_native_host() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let service = root.join("job");
    let workspace = service.join("cube/workspaces/one");
    fs::create_dir_all(&workspace).unwrap();
    let tools = fake_tools(&root, HANG);
    let plan = root.join("plan.json");
    fs::write(
        &plan,
        r#"{"version":1,"build":{"targets":["//app:app"],"artifacts":{"app":{"target":"//app:app","kind":"executable","path":"capture"}}},
          "states":[{"name":"default","app":{"executable":{"kind":"path","root":"artifacts","path":"app/capture"},"cwd":"."},"capture":{"mode":"app_produced"},"output_png":"default.png","timeout_ms":10000}]}"#,
    )
    .unwrap();
    let output = Command::new(fs::canonicalize(env!("RUNNER_BIN")).unwrap())
        .args(["run-once", "--job", "test-job", "--repo", "mono"])
        .args(["--revision", &"a".repeat(40)])
        .arg("--service-root")
        .arg(&service)
        .arg("--plan")
        .arg(&plan)
        .arg("--cube")
        .arg(&tools.cube)
        .arg("--bazel")
        .arg(&tools.bazel)
        .arg("--jj")
        .arg(&tools.jj)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{}: {stderr}", output.status);
    assert!(stderr.contains("exceeded absolute deadline"), "{stderr}");
    let journal = Journal::existing(service.join("jobs/test-job")).unwrap();
    let record = journal.load().unwrap();
    assert_eq!(record.phase, Phase::Complete);
    assert!(record.failure.unwrap().contains("exceeded absolute deadline"));
    assert!(!journal.root.join("quarantine.json").exists());
    assert_hung_processes_gone(&workspace);
}

fn dead_supervisor() -> Identity {
    Identity {
        pid: i32::MAX - 1,
        start_micros: 1,
    }
}

/// A restart after the cleanup budget expired still reconciles, a bounded number
/// of times.
#[test]
fn watchdog_retries_expired_cleanup_of_a_dead_supervisor_a_bounded_number_of_times() {
    for (retries, expected) in [
        (0, Phase::Complete),
        (watchdog::MAX_CLEANUP_RETRIES, Phase::Quarantined),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path()).unwrap();
        let mut r = record(&j);
        let mut host = Machine::default();
        execute(&mut host, &j, &mut r, &plan()).unwrap();
        r.supervisor = dead_supervisor();
        r.phase = Phase::Cleaning;
        r.cleanup_deadline_ms = Some(now_ms() - 1);
        r.cleanup_retries = retries;
        j.save(&r).unwrap();
        assert!(watchdog::tick(&mut host, &j, 30_000).unwrap());
        assert_eq!(j.load().unwrap().phase, expected);
        assert_eq!(host.leases.is_empty(), expected == Phase::Complete);
    }
}

#[test]
fn operator_recovery_clears_quarantine_only_after_cleanup_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path()).unwrap();
    let mut r = record(&j);
    j.save(&r).unwrap();
    let mut host = Machine {
        unregister_failure: true,
        ..Default::default()
    };
    execute(&mut host, &j, &mut r, &plan()).unwrap();
    assert!(cleanup::recover(&mut host, &j).is_err(), "not quarantined yet");
    assert!(cleanup::cleanup(&mut host, &j, &mut r).is_err());
    let marker = j.root.join("quarantine.json");
    fs::write(&marker, "\"unverified\"").unwrap();

    assert!(cleanup::recover(&mut host, &j).is_err());
    assert_eq!(j.load().unwrap().phase, Phase::Quarantined);
    assert!(marker.exists());

    host.unregister_failure = false;
    let lock = j.lock().unwrap();
    assert!(cleanup::recover(&mut host, &j).is_err(), "job is owned");
    drop(lock);
    cleanup::recover(&mut host, &j).unwrap();
    assert_eq!(j.load().unwrap().phase, Phase::Complete);
    assert!(!marker.exists());
    assert!(host.leases.is_empty());
}

const SHARED_ID: &str = "dev.example.app";

/// Run the native unregister step against a scripted LaunchServices database
/// holding the staged bundle, another copy of it and an unrelated app. `on_unregister`
/// edits the records, one file each, in place of `lsregister -u`.
fn unregister_with(on_unregister: &str) -> (Result<()>, String, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let j = Journal::open(tmp.path().join("job")).unwrap();
    let mut r = record(&j);
    let bundle = r.runtime.join("artifacts/app/App.app");
    fs::create_dir_all(&bundle).unwrap();
    let database = tmp.path().join("database");
    fs::create_dir(&database).unwrap();
    for (name, path, identifier) in [
        ("target", bundle.as_path(), SHARED_ID),
        ("copy", Path::new("/other/App.app"), SHARED_ID),
        ("unrelated", Path::new("/other/Editor.app"), "dev.example.editor"),
    ] {
        let entry = format!(
            "{}\nbundle id: x\npath: {} (0x1f)\nidentifier: {identifier}\n",
            "-".repeat(80),
            path.display()
        );
        fs::write(database.join(name), entry).unwrap();
    }
    let lsregister = tmp.path().join("lsregister");
    script(
        &lsregister,
        &format!(
            "cd '{}'\nif test \"$1\" = -dump; then cat ./*; else printf '%s ' \"$@\" > ../calls; {on_unregister}; fi",
            database.display()
        ),
    );
    let mut host = capture_runner::NativeHost {
        commands: Commands {
            helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
        },
        cube: "/bin/false".into(),
        bazel: "/bin/false".into(),
        jj: "/bin/false".into(),
        lsregister,
        bundle_tools: Default::default(),
        window: None,
    };
    j.save(&r).unwrap();
    let result = Host::unregister(&mut host, &j, &mut r, &bundle).map_err(|error| {
        let stderr =
            fs::read_to_string(j.root.join(format!("control/{}.stderr", r.command_sequence))).unwrap_or_default();
        anyhow::anyhow!("{error:#}; unregister command stderr: {stderr}")
    });
    let calls = fs::read_to_string(tmp.path().join("calls")).unwrap_or_default();
    (result, calls, bundle)
}

#[test]
fn unregister_removes_exactly_the_staged_bundle() {
    let (result, calls, bundle) = unregister_with("rm target");
    result.unwrap();
    assert_eq!(calls, format!("-u {} ", bundle.display()));
}

#[test]
fn unregister_fails_while_the_bundle_stays_registered() {
    let (result, _, _) = unregister_with(":");
    assert!(result.unwrap_err().to_string().contains("remains registered"));
}

#[test]
fn unregister_requires_only_same_identifier_registrations_to_survive() {
    let (result, _, _) = unregister_with("rm target unrelated");
    result.unwrap();
    let (result, _, _) = unregister_with("rm target copy");
    assert!(result.unwrap_err().to_string().contains("same identifier"));
}

/// The hermetic sandbox does not grant the system archive or signing tools, so
/// stand-ins record the calls and `ditto` "extracts" a prepared bundle.
#[cfg(target_os = "macos")]
#[test]
fn zipped_app_bundle_is_staged_and_verified() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let prepared = root.join("prepared/App.app/Contents");
    fs::create_dir_all(&prepared).unwrap();
    fs::write(prepared.join("Info.plist"), "plist").unwrap();
    let archive = root.join("App.zip");
    fs::write(&archive, "zip").unwrap();
    let entries = root.join("entries");
    let calls = root.join("calls");

    let j = Journal::open(root.join("job")).unwrap();
    let mut r = record(&j);
    let workspace = r.pool.join("workspaces/one");
    fs::create_dir_all(&workspace).unwrap();
    r.lease = Some(Lease {
        id: "exact-lease".into(),
        workspace,
    });
    let tool = |name: &str, body: String| {
        let path = root.join(name);
        script(&path, &body);
        path
    };
    let bazel = tool(
        "bazel",
        format!(
            "case \"$1\" in info) printf '%s' '{}' ;; cquery) printf '%s' '{}' ;; esac",
            root.display(),
            archive.display()
        ),
    );
    let mut host = capture_runner::NativeHost {
        commands: Commands {
            helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
        },
        cube: "/bin/false".into(),
        bazel,
        jj: "/bin/false".into(),
        lsregister: "/bin/false".into(),
        bundle_tools: capture_runner::BundleTools {
            unzip: tool("unzip", format!("cat '{}'", entries.display())),
            ditto: tool(
                "ditto",
                format!("cp -R '{}' \"$4/\"", root.join("prepared/App.app").display()),
            ),
            codesign: tool("codesign", format!("printf '%s ' \"$@\" > '{}'", calls.display())),
        },
        window: None,
    };
    j.save(&r).unwrap();

    // An archive carrying anything beside the declared bundle is refused.
    for (listing, refusal) in [
        ("App.app/Contents/Info.plist\nextra\n", "undeclared archive root"),
        ("App.app/../escape\n", "unsafe archive entry"),
    ] {
        fs::write(&entries, listing).unwrap();
        let error = Host::build(&mut host, &j, &mut r, &plan()).unwrap_err();
        assert!(error.to_string().contains(refusal), "{error:#}");
        assert!(!calls.exists());
    }

    fs::write(&entries, "App.app/\nApp.app/Contents/Info.plist\n").unwrap();
    Host::build(&mut host, &j, &mut r, &plan()).unwrap();
    let staged = r.runtime.join("artifacts/app/App.app");
    assert!(staged.join("Contents/Info.plist").is_file());
    assert!(j.load().unwrap().bundles.contains(&staged));
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        format!("--verify --deep --strict {} ", staged.display())
    );
}

fn run_jj(jj: &Path, workspace: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new(jj)
        .args(args)
        .current_dir(workspace)
        .env("JJ_USER", "Test")
        .env("JJ_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "jj {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn init_real_jj_workspace(jj: &Path, workspace: &Path) -> String {
    fs::create_dir_all(workspace).unwrap();
    run_jj(jj, workspace, &["git", "init"]);
    fs::write(workspace.join(".gitignore"), "*.ignored\n").unwrap();
    fs::write(workspace.join("tracked.txt"), "base\n").unwrap();
    fs::write(workspace.join("remove.txt"), "keep-me\n").unwrap();
    run_jj(jj, workspace, &["commit", "-m", "base"]);
    run_jj(jj, workspace, &["log", "--no-graph", "-r", "@-", "-T", "commit_id"])
        .trim()
        .to_owned()
}

fn write_overlay_source(
    source_dir: &Path,
    revision: &str,
    entries: Vec<(capture_protocol::v1::SourceEntry, Option<&[u8]>)>,
) {
    use prost::Message;
    fs::create_dir_all(source_dir).unwrap();
    let mut proto_entries = Vec::new();
    for (index, (entry, bytes)) in entries.into_iter().enumerate() {
        if let Some(bytes) = bytes {
            fs::write(source_dir.join(capture_runner::overlay::blob_name(index)), bytes).unwrap();
        }
        proto_entries.push(entry);
    }
    let base = capture_protocol::v1::PinnedSource {
        repository: "mono".into(),
        commit_sha: revision.into(),
        ..Default::default()
    };
    let manifest = capture_protocol::v1::SourceManifest {
        content_digest: capture_protocol::source::content_digest(&base, &proto_entries),
        base: Some(base),
        entries: proto_entries,
    };
    fs::write(
        source_dir.join(capture_runner::overlay::MANIFEST_FILE),
        manifest.encode_to_vec(),
    )
    .unwrap();
}

#[test]
fn overlay_cleanup_discards_applied_tree_and_interrupted_ignored_files_in_real_jj() {
    use capture_protocol::v1::source_entry::Change;
    use capture_protocol::v1::{RegularFile, SourceEntry};

    let jj = fs::canonicalize(env!("JJ_BIN")).unwrap();
    let file_entry = |path: &str, content: &'static [u8]| {
        (
            SourceEntry {
                path: path.into(),
                change: Some(Change::File(RegularFile {
                    size: content.len() as u64,
                    sha256: capture_protocol::sha256_hex(content),
                    executable: false,
                })),
            },
            Some(content),
        )
    };
    let delete_entry = |path: &str| {
        (
            SourceEntry {
                path: path.into(),
                change: Some(Change::Deleted(true)),
            },
            None,
        )
    };

    // 1. Successful overlay job: overlay is applied, built, captured, and discarded before release.
    {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path().join("job")).unwrap();
        let mut r = record(&j);
        let workspace = r.pool.join("workspaces/one");
        let revision = init_real_jj_workspace(&jj, &workspace);
        r.revision = revision.clone();
        write_overlay_source(
            &j.root.join(capture_runner::job::SOURCE_DIR),
            &revision,
            vec![
                file_entry("tracked.txt", b"overlay\n"),
                file_entry("added.txt", b"new-file\n"),
                delete_entry("remove.txt"),
            ],
        );

        let output_base = tmp.path().join("bazel-output");
        fs::create_dir(&output_base).unwrap();
        let cube = tmp.path().join("cube");
        script(
            &cube,
            &format!(
                r#"
case "$2" in
lease)
  printf '{{"workspace":{{"lease_id":"exact-lease","workspace_path":"%s/workspaces/one"}}}}' "$CUBE_DATA_DIR"
  touch "$CUBE_DATA_DIR/leased" ;;
list)
  if test -f "$CUBE_DATA_DIR/leased"; then
    printf '{{"workspaces":[{{"task":"capture/test-job","lease_id":"exact-lease","workspace_path":"%s/workspaces/one"}}]}}' "$CUBE_DATA_DIR"
  else printf '{{"workspaces":[]}}'; fi ;;
goto) printf '{{}}' ;;
heartbeat) printf '{{}}' ;;
release)
  test "$5" = --force-reset
  # The overlay must already be discarded before release is invoked.
  diff="$('{}' -R "$CUBE_DATA_DIR/workspaces/one" diff --from '{}' --to @ --summary)"
  test -z "$diff"
  rm "$CUBE_DATA_DIR/leased"
  printf '{{"workspace":{{"lease_id":null}},"reset_failed":false,"preserved_unpushed_work":false,"processes":{{"error":null,"survivors":[],"unknown_cwd":[]}}}}' ;;
*) exit 40 ;;
esac
"#,
                jj.display(),
                revision
            ),
        );
        let app = tmp.path().join("capture");
        script(
            &app,
            r#"
test "$(cat tracked.txt)" = overlay
test "$(cat added.txt)" = new-file
test ! -e remove.txt
printf '\211PNG\r\n\032\n\000\000\000\015IHDR\000\000\000\001\000\000\000\001' > "$1"
"#,
        );
        let bazel = tmp.path().join("bazel");
        script(
            &bazel,
            &format!(
                r#"
case "$1" in
info) printf '%s' '{}' ;;
build) ;;
cquery) printf '%s' '{}' ;;
*) exit 44 ;;
esac
"#,
                output_base.display(),
                app.display()
            ),
        );
        let mut plan = plan();
        plan.build.artifacts.get_mut("app").unwrap().kind = capture_protocol::plan::ArtifactKind::Executable;
        plan.build.artifacts.get_mut("app").unwrap().path = "capture".into();
        plan.states[0].app.executable = capture_protocol::plan::Argument::Path {
            root: capture_protocol::plan::Root::Artifacts,
            path: "app/capture".into(),
        };
        plan.states[0].app.argv.push(capture_protocol::plan::Argument::Path {
            root: capture_protocol::plan::Root::Output,
            path: "default.png".into(),
        });
        let mut host = capture_runner::NativeHost {
            commands: Commands {
                helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
            },
            cube,
            bazel,
            jj: jj.clone(),
            lsregister: "/bin/false".into(),
            bundle_tools: Default::default(),
            window: None,
        };
        j.save(&r).unwrap();
        run(&mut host, &j, &mut r, &plan).unwrap();
        assert_eq!(r.phase, Phase::Complete);
        assert_eq!(fs::read_to_string(workspace.join("tracked.txt")).unwrap(), "base\n");
        assert_eq!(fs::read_to_string(workspace.join("remove.txt")).unwrap(), "keep-me\n");
        assert!(!workspace.join("added.txt").exists());
        assert!(
            run_jj(
                &jj,
                &workspace,
                &["diff", "--from", &revision, "--to", "@", "--summary"]
            )
            .trim()
            .is_empty()
        );
    }

    // Rejected and interrupted applies must restore the tree and release the slot.
    for scenario in [
        "ignored",
        "file-parent",
        "symlink-parent",
        "nested-repo",
        "before-deletion",
        "long-path",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path().join("job")).unwrap();
        let mut r = record(&j);
        let workspace = r.pool.join("workspaces/one");
        init_real_jj_workspace(&jj, &workspace);
        std::os::unix::fs::symlink("tracked.txt", workspace.join("parent-link")).unwrap();
        run_jj(&jj, &workspace, &["commit", "-m", "tracked symlink"]);
        let revision = run_jj(&jj, &workspace, &["log", "--no-graph", "-r", "@-", "-T", "commit_id"]);
        fs::create_dir_all(workspace.join("repo.ignored/.git")).unwrap();
        fs::write(workspace.join("repo.ignored/keep"), "nested content").unwrap();
        r.revision = revision.clone();
        r.lease_requested = true;
        r.lease = Some(Lease {
            id: "exact-lease".into(),
            workspace: fs::canonicalize(&workspace).unwrap(),
        });
        r.overlay_applied = true;
        let source_dir = j.root.join(capture_runner::job::SOURCE_DIR);
        let mut entries = match scenario {
            "before-deletion" => vec![
                delete_entry("tracked.txt"),
                file_entry("tracked.txt/child", b"replacement\n"),
            ],
            _ => vec![file_entry("remove.txt", b"partial\n")],
        };
        // Every name is legal, but the joined path exceeds any host's PATH_MAX.
        let long_path = vec!["n".repeat(255); 16].join("/");
        let rejected_path = match scenario {
            "file-parent" => Some("tracked.txt/child"),
            "symlink-parent" => Some("parent-link/child"),
            "nested-repo" => Some("repo.ignored/child"),
            "long-path" => Some(long_path.as_str()),
            _ => None,
        };
        if let Some(path) = rejected_path {
            entries.push(file_entry(path, b"rejected\n"));
        }
        entries.push(file_entry("nested/secret.ignored", b"ignored-data\n"));
        write_overlay_source(&source_dir, &revision, entries);
        let manifest = capture_runner::overlay::read_manifest(&source_dir).unwrap();
        if scenario != "before-deletion" {
            let result = capture_runner::overlay::apply(&source_dir, &workspace, &manifest);
            if let Some(path) = rejected_path {
                assert!(format!("{:#}", result.unwrap_err()).contains(path));
            } else {
                result.unwrap();
            }
        }
        // Model an ignored file left by an interrupted apply. It comes after
        // the unowned entry, so cleanup must continue past that entry.
        fs::create_dir_all(workspace.join("nested")).unwrap();
        fs::write(workspace.join("nested/secret.ignored"), "ignored-data\n").unwrap();
        fs::write(r.pool.join("leased"), b"").unwrap();

        let cube = tmp.path().join("cube");
        script(
            &cube,
            r#"
case "$2" in
list)
  if test -f "$CUBE_DATA_DIR/leased"; then
    printf '{"workspaces":[{"task":"capture/test-job","lease_id":"exact-lease","workspace_path":"%s/workspaces/one"}]}' "$CUBE_DATA_DIR"
  else printf '{"workspaces":[]}'; fi ;;
release)
  test "$5" = --force-reset
  rm "$CUBE_DATA_DIR/leased"
  printf '{"workspace":{"lease_id":null},"reset_failed":false,"preserved_unpushed_work":false,"processes":{"error":null,"survivors":[],"unknown_cwd":[]}}' ;;
*) exit 40 ;;
esac
"#,
        );
        let mut host = capture_runner::NativeHost {
            commands: Commands {
                helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
            },
            cube,
            bazel: "/bin/false".into(),
            jj: jj.clone(),
            lsregister: "/bin/false".into(),
            bundle_tools: Default::default(),
            window: None,
        };
        j.save(&r).unwrap();
        cleanup::cleanup(&mut host, &j, &mut r).unwrap();
        assert_eq!(r.phase, Phase::Complete, "{scenario}");
        assert_eq!(j.load().unwrap().phase, Phase::Complete);
        assert!(!r.pool.join("leased").exists(), "{scenario}");
        assert_eq!(
            fs::read_to_string(workspace.join("repo.ignored/keep")).unwrap(),
            "nested content"
        );
        assert_eq!(
            fs::read_link(workspace.join("parent-link")).unwrap(),
            Path::new("tracked.txt")
        );
        assert!(!workspace.join("nested/secret.ignored").exists());
        assert!(!workspace.join("nested").exists());
        assert_eq!(fs::read_to_string(workspace.join("tracked.txt")).unwrap(), "base\n");
        assert!(
            run_jj(
                &jj,
                &workspace,
                &["diff", "--from", &revision, "--to", "@", "--summary"]
            )
            .trim()
            .is_empty()
        );
    }

    // 3. Cube reporting preserved_unpushed_work=true or reset_failed=true fails verification and quarantines.
    for (flag, expected) in [
        (
            r#""reset_failed":false,"preserved_unpushed_work":true"#,
            "preserved unpushed work",
        ),
        (
            r#""reset_failed":true,"preserved_unpushed_work":false"#,
            "failed to reset workspace",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let j = Journal::open(tmp.path().join("job")).unwrap();
        let mut r = record(&j);
        let workspace = r.pool.join("workspaces/one");
        fs::create_dir_all(&workspace).unwrap();
        r.lease_requested = true;
        r.lease = Some(Lease {
            id: "exact-lease".into(),
            workspace: fs::canonicalize(&workspace).unwrap(),
        });
        fs::write(r.pool.join("leased"), b"").unwrap();
        let cube = tmp.path().join("cube");
        script(
            &cube,
            &format!(
                r#"
case "$2" in
list)
  if test -f "$CUBE_DATA_DIR/leased"; then
    printf '{{"workspaces":[{{"task":"capture/test-job","lease_id":"exact-lease","workspace_path":"%s/workspaces/one"}}]}}' "$CUBE_DATA_DIR"
  else printf '{{"workspaces":[]}}'; fi ;;
release)
  rm "$CUBE_DATA_DIR/leased"
  printf '{{"workspace":{{"lease_id":null}},{flag},"processes":{{"error":null,"survivors":[],"unknown_cwd":[]}}}}' ;;
*) exit 40 ;;
esac
"#
            ),
        );
        let mut host = capture_runner::NativeHost {
            commands: Commands {
                helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
            },
            cube,
            bazel: "/bin/false".into(),
            jj: jj.clone(),
            lsregister: "/bin/false".into(),
            bundle_tools: Default::default(),
            window: None,
        };
        j.save(&r).unwrap();
        let err = cleanup::cleanup(&mut host, &j, &mut r).unwrap_err();
        assert!(format!("{err:#}").contains(expected), "{err:#}");
        assert_eq!(r.phase, Phase::Quarantined);
    }
}

#[test]
fn ignored_overlay_parents_are_pruned_before_real_jj_restore() {
    use capture_protocol::v1::source_entry::Change;
    use capture_protocol::v1::{RegularFile, SourceEntry};
    use capture_runner::overlay::{apply, discard_paths, read_manifest, reconcile};
    let jj = fs::canonicalize(env!("JJ_BIN")).unwrap();
    for interrupted in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let revision = init_real_jj_workspace(&jj, &workspace);
        let source = tmp.path().join("source");
        write_overlay_source(
            &source,
            &revision,
            vec![
                (
                    SourceEntry {
                        path: "tracked.txt".into(),
                        change: Some(Change::Deleted(true)),
                    },
                    None,
                ),
                (
                    SourceEntry {
                        path: "tracked.txt/sub/secret.ignored".into(),
                        change: Some(Change::File(RegularFile {
                            size: 1,
                            sha256: capture_protocol::sha256_hex(b"x"),
                            executable: false,
                        })),
                    },
                    Some(b"x"),
                ),
            ],
        );
        let manifest = read_manifest(&source).unwrap();
        let applied = apply(&source, &workspace, &manifest).unwrap();
        if interrupted {
            fs::remove_file(workspace.join("tracked.txt/sub/secret.ignored")).unwrap();
        } else {
            let differing = run_jj(&jj, &workspace, &["diff", "--name-only"]);
            assert!(reconcile(&applied, &differing, &workspace).is_err());
            assert!(!workspace.join("tracked.txt").exists());
        }
        discard_paths(&workspace, &manifest).unwrap();
        run_jj(&jj, &workspace, &["restore", "--from", &revision]);
        assert_eq!(fs::read_to_string(workspace.join("tracked.txt")).unwrap(), "base\n");
    }
}
