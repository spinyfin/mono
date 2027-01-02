use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use boss_execution_contracts::CubeWorkspaceStatus;
use boss_host_execution::process::workspace_procs::{SystemWorkspaceProcessTable, claude_scratchpad_roots_in};
use boss_protocol::{
    CreateExecutionInput, ExecutionKind, ExecutionStatus, FinishExecutionRunInput, WorkExecution, WorkRun,
};

use super::*;
use crate::config::ReaperMode;
use crate::feature_flags::{
    FeatureFlagsStore,
    orphan_process_reaper::{
        ORPHAN_PROCESS_REAPER_ENFORCE_FLAG, ORPHAN_PROCESS_REAPER_FLAG, ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG,
        ORPHAN_SCRATCH_TREE_SWEEP_FLAG,
    },
};
use crate::live_worker_state::LiveWorkerStateRegistry;
use crate::test_support::{
    Escape, create_ready_chore_execution, create_test_chore, create_test_product, log_capture, open_db, spawn_escaped,
};
use boss_protocol::WorkItemBinding;

struct OwnedChild(Child);

impl OwnedChild {
    fn pid(&self) -> i32 {
        self.0.id() as i32
    }

    fn is_alive(&mut self) -> bool {
        match self.0.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => pid_alive(self.pid()),
            Err(_) => false,
        }
    }

    fn exited_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if !self.is_alive() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        !self.is_alive()
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct KillPidOnDrop(i32);

impl Drop for KillPidOnDrop {
    fn drop(&mut self) {
        if self.0 > 1 {
            // SAFETY: positive PID spawned by this test; no-op if already exited.
            unsafe {
                libc::kill(self.0, libc::SIGKILL);
            }
        }
    }
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 probes existence without delivering a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn wait_until_dead(pid: i32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    !pid_alive(pid)
}

fn dead_pid() -> i32 {
    let mut child = Command::new("true").spawn().expect("spawn true");
    let pid = child.id() as i32;
    let _ = child.wait();
    pid
}

fn test_options(claude_tmp: &Path, registry_dir: &Path, extra_pool_roots: Vec<PathBuf>) -> ReaperScanOptions {
    // SAFETY: `geteuid` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ReaperScanOptions {
        claude_tmp_root: claude_tmp.to_path_buf(),
        uid,
        process_registry_root: Some(registry_dir.to_path_buf()),
        extra_workspace_roots: extra_pool_roots,
        teardown_grace: Duration::from_millis(300),
    }
}

fn create_scratch_tree_with_marker(claude_tmp: &Path, workspace_path: &Path) -> (PathBuf, PathBuf) {
    // SAFETY: `geteuid` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let roots = claude_scratchpad_roots_in(claude_tmp, uid, workspace_path);
    let scratch_root = roots.into_iter().next().expect("workspace scratchpad root");
    let session_dir = scratch_root.join("session-1/scratchpad");
    std::fs::create_dir_all(&session_dir).expect("create scratch tree");
    let marker = session_dir.join("note.txt");
    std::fs::write(&marker, "scratch artifact").expect("write scratch marker");
    (scratch_root, marker)
}

fn cube_ws(
    workspace_id: &str,
    workspace_path: &Path,
    state: &str,
    lease_id: Option<&str>,
    last_task: Option<&str>,
) -> CubeWorkspaceStatus {
    CubeWorkspaceStatus {
        workspace_id: workspace_id.to_owned(),
        workspace_path: workspace_path.to_path_buf(),
        state: state.to_owned(),
        lease_id: lease_id.map(str::to_owned),
        holder: lease_id.map(|_| "boss-worker".to_owned()),
        task: None,
        last_task: last_task.map(str::to_owned),
        leased_at_epoch_s: None,
        lease_generation: Some(1),
        lease_expires_at_epoch_s: None,
    }
}

fn register_live_slot(live_states: &LiveWorkerStateRegistry, slot_id: u8, exec: &WorkExecution, shell_pid: i32) {
    live_states.register_spawn(
        slot_id,
        &exec.id,
        "claude-opus-4-7",
        shell_pid,
        Some(WorkItemBinding {
            work_item_id: exec.work_item_id.clone(),
            work_item_name: "test chore".to_owned(),
            execution_id: exec.id.clone(),
        }),
    );
}

fn start_worker_execution(
    db: &WorkDb,
    name: &str,
    lease_id: &str,
    workspace_id: &str,
    workspace_path: &Path,
    shell_pid: i32,
) -> (WorkExecution, WorkRun) {
    let product = create_test_product(db);
    let chore = create_test_chore(db, product.id, name);
    let execution = create_ready_chore_execution(db, chore.id);
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker",
            "mono",
            lease_id,
            workspace_id,
            &workspace_path.display().to_string(),
        )
        .expect("start_execution_run");
    db.set_run_shell_pid_for_execution(&execution.id, i64::from(shell_pid))
        .expect("set_run_shell_pid_for_execution");
    (execution, run)
}

fn finish_and_release_execution(db: &WorkDb, execution_id: &str, run_id: &str, lease_id: &str) -> WorkExecution {
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(execution_id)
            .run_id(run_id)
            .execution_status(ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .expect("finish_execution_run");
    assert!(
        db.claim_execution_workspace_release(execution_id, lease_id)
            .expect("claim_execution_workspace_release")
    );
    let claimed = db.get_execution(execution_id).expect("get claimed execution");
    db.finish_execution_workspace_release(&claimed)
        .expect("finish_execution_workspace_release");
    let released = db.get_execution(execution_id).expect("get released execution");
    assert!(released.status.is_terminal());
    assert!(released.cube_lease_id.is_none());
    assert!(released.cube_workspace_id.is_none());
    released
}

fn spawn_reparented_shell_loop(cwd: &Path) -> (i32, KillPidOnDrop) {
    // Under Bazel's Seatbelt sandbox (`tools/test-sandbox/repositories.bzl`),
    // `PATH` exposes audited platform shells (`sh`, `bash`), while `/bin/zsh`
    // is blocked unless declared via `@host_login_shell`. Try `zsh` on `PATH`
    // first, falling back to `sh` (also a macOS platform binary whose
    // `KERN_PROCARGS2` environment is hidden by the kernel).
    let spawn_with = |shell: &str| {
        Command::new(shell)
            .arg("-c")
            .arg("( while :; do sleep 1; done ) >/dev/null 2>&1 </dev/null & echo $!")
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .env_remove("BOSS_RUN_ID")
            .env_remove("BOSS_SPAWN_TOKEN")
            .output()
    };
    let output = match spawn_with("zsh") {
        Ok(out) => out,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            spawn_with("sh").expect("spawn non-interactive sh subshell loop")
        }
        Err(err) => panic!("spawn non-interactive zsh subshell loop: {err:?}"),
    };
    assert!(output.status.success(), "shell exited {:?}", output.status);
    let pid: i32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("parse backgrounded subshell pid");

    // Wait briefly until the parent shell exit re-parents the subshell to pid 1.
    let table = SystemWorkspaceProcessTable;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(snap) = table.snapshot(pid)
            && snap.ppid == 1
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    (pid, KillPidOnDrop(pid))
}

#[test]
fn feature_flags_default_to_enforce_and_support_independent_process_and_scratch_controls() {
    let dir = tempfile::TempDir::new().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));
    let cfg = crate::config::WorkConfig::builder()
        .cwd(dir.path().to_path_buf())
        .db_path(dir.path().join("boss.db"))
        .build();

    let policy = OrphanReaperPolicy::from_runtime(&cfg, flags.clone());
    assert_eq!(policy.process_mode(), ReaperMode::Enforce);
    assert_eq!(policy.scratch_mode(), ReaperMode::Enforce);

    // Downgrade scratch-tree deletion to log-only while process killing stays enforced.
    flags.set(ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG, false).unwrap();
    assert_eq!(policy.process_mode(), ReaperMode::Enforce);
    assert_eq!(policy.scratch_mode(), ReaperMode::LogOnly);

    // Turn scratch-tree sweep completely off while process killing stays enforced.
    flags.set(ORPHAN_SCRATCH_TREE_SWEEP_FLAG, false).unwrap();
    assert_eq!(policy.process_mode(), ReaperMode::Enforce);
    assert_eq!(policy.scratch_mode(), ReaperMode::Off);

    // Re-enable and enforce scratch-tree deletion, then downgrade and disable process reaper.
    flags.set(ORPHAN_SCRATCH_TREE_SWEEP_FLAG, true).unwrap();
    flags.set(ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG, true).unwrap();
    flags.set(ORPHAN_PROCESS_REAPER_ENFORCE_FLAG, false).unwrap();
    assert_eq!(policy.process_mode(), ReaperMode::LogOnly);
    assert_eq!(policy.scratch_mode(), ReaperMode::Enforce);

    flags.set(ORPHAN_PROCESS_REAPER_FLAG, false).unwrap();
    assert_eq!(policy.process_mode(), ReaperMode::Off);
    assert_eq!(policy.scratch_mode(), ReaperMode::Enforce);
}

/// Requirement 3a: A live worker whose engine restarted mid-run and was
/// re-adopted (including the window while it was inferred `orphaned` with a
/// still-live shell PID before `readopt_inferred_terminal_execution`, as well
/// as after re-adoption restores `running` and `LiveWorkerStateRegistry`) must
/// have ZERO processes or scratch trees selected.
#[test]
fn live_worker_across_engine_restart_and_readoption_has_nothing_selected() {
    let (_db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let ws_path = pool_root.join("mono-agent-readopt");
    std::fs::create_dir_all(&ws_path).unwrap();
    let (_scratch_root, scratch_marker) = create_scratch_tree_with_marker(&claude_tmp, &ws_path);

    // Simulate the live worker pane shell and a child tool process running inside
    // the workspace and its scratch tree across an engine restart.
    let mut worker_shell = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(&ws_path)
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn simulated worker shell"),
    );
    let mut shell_child = OwnedChild(
        Command::new("python3")
            .args([
                "-c",
                "import subprocess,sys,time; p=subprocess.Popen(['sleep','120']); open(sys.argv[1],'w').write(str(p.pid)); time.sleep(120)",
                scratch_marker.parent().unwrap().join("grandchild.pid").to_str().unwrap(),
            ])
            .current_dir(scratch_marker.parent().unwrap())
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn worker tool child"),
    );

    let (exec, _run) = start_worker_execution(
        &db,
        "mid-run-worker",
        "lease-readopt",
        "mono-agent-readopt",
        &ws_path,
        worker_shell.pid(),
    );
    let detached_with_run_id = spawn_escaped(Escape::Nohup, &ws_path, Some(&exec.id));

    // Simulate a false `orphaned` inference across engine restart BEFORE
    // `LiveWorkerStateRegistry` is populated and even if Cube's listing were
    // temporarily out of sync: the recorded `shell_pid` is still alive!
    db.mark_execution_orphaned(&exec.id, "simulated false orphan before re-adoption")
        .unwrap();
    let empty_live_states = LiveWorkerStateRegistry::new();
    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let table = SystemWorkspaceProcessTable;

    // Case 1: Pre-readoption (`status == Orphaned`, `live_states` empty, even if
    // Cube reported `"free"`): recorded `shell_pid` is alive -> nothing selected!
    let stale_free_listing = vec![cube_ws("mono-agent-readopt", &ws_path, "free", None, Some(&exec.id))];
    let pre_outcome = scan_and_act(
        &db,
        &stale_free_listing,
        &empty_live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert!(
        pre_outcome.process_candidates.is_empty(),
        "live shell awaiting re-adoption must not have any processes selected: {:?}",
        pre_outcome.process_candidates
    );
    assert!(
        pre_outcome.scratch_candidates.is_empty(),
        "live shell awaiting re-adoption must not have its scratch tree selected: {:?}",
        pre_outcome.scratch_candidates
    );

    // Case 2: Engine re-adopts the worker (`readopt_inferred_terminal_execution`
    // transitions `Orphaned` -> `Running`, and `LiveWorkerStateRegistry` tracks it).
    let (readopted, transitioned) = db
        .readopt_inferred_terminal_execution(
            &exec.id,
            "live pane converged after restart",
            Some(i64::from(worker_shell.pid())),
        )
        .expect("readopt_inferred_terminal_execution");
    assert!(transitioned);
    assert_eq!(readopted.status, ExecutionStatus::Running);

    let live_states = LiveWorkerStateRegistry::new();
    register_live_slot(&live_states, 1, &readopted, worker_shell.pid());

    let leased_listing = vec![cube_ws(
        "mono-agent-readopt",
        &ws_path,
        "leased",
        Some("lease-readopt"),
        None,
    )];
    let post_outcome = scan_and_act(
        &db,
        &leased_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert!(post_outcome.process_candidates.is_empty());
    assert!(post_outcome.scratch_candidates.is_empty());
    assert!(worker_shell.is_alive());
    assert!(shell_child.is_alive());
    assert!(detached_with_run_id.is_alive());
    assert!(
        scratch_marker.exists(),
        "re-adopted worker scratch tree must remain intact"
    );
}

/// Requirement 3b: A workspace released by Run 1 and leased by Run 2 while an
/// old orphan from Run 1 is still running inside it:
/// - Run 1's orphan MUST be selected (logged with all required fields and left
///   alive in `log-only`; killed in `enforce`).
/// - Run 2's live processes (both carrying Run 2's `BOSS_RUN_ID` and platform
///   binaries / unattributed tools running inside the leased workspace or its
///   scratch tree) and the leased workspace's scratch tree MUST NOT be selected.
#[test]
fn released_workspace_re_leased_to_next_run_selects_only_old_orphan_and_spares_new_run() {
    let logs = log_capture::install();
    let (_db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let ws_path = pool_root.join("mono-agent-shared");
    std::fs::create_dir_all(&ws_path).unwrap();
    let (_scratch_root, scratch_marker) = create_scratch_tree_with_marker(&claude_tmp, &ws_path);

    // Run 1 ran in `mono-agent-shared`, left an orphan running inside `ws_path`,
    // then finished and released its lease.
    let (run1, run1_row) = start_worker_execution(&db, "run-1", "lease-1", "mono-agent-shared", &ws_path, dead_pid());
    let old_orphan = spawn_escaped(Escape::Nohup, &ws_path, Some(&run1.id));
    let _run1 = finish_and_release_execution(&db, &run1.id, &run1_row.id, "lease-1");

    // Run 2 now leases the exact same workspace `mono-agent-shared`.
    let mut run2_shell = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(&ws_path)
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn run2 shell"),
    );
    let (run2, _run2_row) =
        start_worker_execution(&db, "run-2", "lease-2", "mono-agent-shared", &ws_path, run2_shell.pid());
    let run2_tagged_job = spawn_escaped(Escape::Nohup, &ws_path, Some(&run2.id));
    // Also spawn an unattributed platform binary (`sleep`) inside the re-leased
    // workspace and its scratch tree (as a subshell of Run 2 on macOS would look).
    let mut run2_untagged_ws_tool = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(&ws_path)
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn untagged tool in leased workspace"),
    );
    let mut run2_untagged_scratch_tool = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(scratch_marker.parent().unwrap())
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn untagged tool in leased scratch tree"),
    );
    // Also spawn a job carrying a foreign `BOSS_RUN_ID` (as from a separate
    // isolated test engine on the same machine) — must never be selected!
    let foreign_engine_job = spawn_escaped(Escape::Nohup, sandbox.path(), Some("exec_foreign_isolated_engine"));

    let live_states = LiveWorkerStateRegistry::new();
    register_live_slot(&live_states, 1, &run2, run2_shell.pid());
    let cube_listing = vec![cube_ws(
        "mono-agent-shared",
        &ws_path,
        "leased",
        Some("lease-2"),
        Some(&run1.id),
    )];
    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let table = SystemWorkspaceProcessTable;

    // Pass 1: `log-only` mode selects ONLY `old_orphan`, records all
    // required audit fields, and acts on nothing.
    logs.lock().clear();
    let log_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::LogOnly, ReaperMode::LogOnly),
        &options,
    );
    assert_eq!(log_outcome.process_mode, ReaperMode::LogOnly);
    assert_eq!(log_outcome.scratch_mode, ReaperMode::LogOnly);
    assert_eq!(
        log_outcome
            .process_candidates
            .iter()
            .map(|c| c.process.pid)
            .collect::<Vec<_>>(),
        vec![old_orphan.pid()]
    );
    assert!(
        log_outcome.scratch_candidates.is_empty(),
        "leased workspace scratch tree must never be selected: {:?}",
        log_outcome.scratch_candidates
    );
    let cand = &log_outcome.process_candidates[0];
    assert_eq!(cand.run_id, run1.id);
    assert_eq!(cand.workspace, "mono-agent-shared");
    assert!(cand.reason.contains(&run1.id), "reason={}", cand.reason);
    assert!(old_orphan.is_alive(), "log-only must not kill old_orphan");

    let text = String::from_utf8_lossy(&logs.lock()).into_owned();
    for expected in [
        "action=\"would_kill\"",
        &format!("pid={}", old_orphan.pid()),
        "command=",
        "age_secs=",
        "cwd=",
        &format!("run={}", run1.id),
        "workspace=mono-agent-shared",
        "reason=",
    ] {
        assert!(
            text.contains(expected),
            "expected `{expected}` in structured log-only output, got:\n{text}"
        );
    }

    // Pass 2: `enforce` mode kills ONLY `old_orphan` and leaves Run 2's
    // processes, the foreign engine job, and the leased scratch tree untouched.
    let enforce_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert_eq!(enforce_outcome.killed_pids, vec![old_orphan.pid()]);
    assert!(old_orphan.exited_within(Duration::from_secs(5)));
    assert!(run2_shell.is_alive(), "Run 2 shell must survive");
    assert!(run2_tagged_job.is_alive(), "Run 2 BOSS_RUN_ID job must survive");
    assert!(run2_untagged_ws_tool.is_alive(), "Run 2 workspace tool must survive");
    assert!(
        run2_untagged_scratch_tool.is_alive(),
        "Run 2 scratch-tree tool must survive"
    );
    assert!(foreign_engine_job.is_alive(), "foreign engine job must survive");
    assert!(scratch_marker.exists(), "Run 2 leased scratch tree must survive");
}

/// Requirement 3c: A warm Bazel server for an unleased workspace — even when it
/// inherited a finished worker's `BOSS_RUN_ID` and has its `cwd` in the
/// unleased workspace — must NEVER be selected, whereas a stranded test binary
/// inside that server's Bazel output base IS selected.
#[test]
fn warm_bazel_server_is_never_selected_even_with_finished_run_id_in_unleased_workspace() {
    let (_db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let output_base = sandbox.path().join("bazel-output-base");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::create_dir_all(&output_base).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let ws_path = pool_root.join("mono-agent-bazel");
    std::fs::create_dir_all(&ws_path).unwrap();

    let (finished_run, finished_run_row) = start_worker_execution(
        &db,
        "bazel-starter",
        "lease-b",
        "mono-agent-bazel",
        &ws_path,
        dead_pid(),
    );
    let finished_run = finish_and_release_execution(&db, &finished_run.id, &finished_run_row.id, "lease-b");

    // 1. Resident Bazel server carrying `BOSS_RUN_ID=<finished_run>`, with
    //    `argv[0] = bazel(<workspace>)`, `-jar .../A-server.jar`,
    //    `--workspace_directory=`, `--output_base=`, and its PID recorded in
    //    `<output_base>/server/server.pid.txt` (matching `boss-worker-processes`).
    //    Resolve `sys.executable` directly so macOS's `/usr/bin/python3` shim
    //    does not re-exec and overwrite `argv[0]`.
    let real_python = String::from_utf8(
        Command::new("python3")
            .args([
                "-c",
                "from pathlib import Path; import sys; p = Path(sys.prefix) / 'Resources/Python.app/Contents/MacOS/Python'; print(p if p.exists() else sys.executable, end='')",
            ])
            .output()
            .expect("resolve real python binary")
            .stdout,
    )
    .expect("utf-8 python executable path");
    let server_dir = output_base.join("server");
    std::fs::create_dir_all(&server_dir).unwrap();
    let mut bazel_server = OwnedChild(
        Command::new(&real_python)
            .arg0("bazel(mono-agent-bazel)")
            .args([
                "-c",
                "import time; time.sleep(120)",
                "-jar",
                "/cache/install/deadbeef/A-server.jar",
                &format!("--output_base={}", output_base.display()),
                &format!("--workspace_directory={}", ws_path.display()),
            ])
            .current_dir(&ws_path)
            .stdin(Stdio::null())
            .env("BOSS_RUN_ID", &finished_run.id)
            .spawn()
            .expect("spawn resident bazel server look-alike"),
    );
    std::fs::write(server_dir.join("server.pid.txt"), format!("{}\n", bazel_server.pid())).unwrap();

    // 2. Stranded test binary sitting in a sandbox inside `output_base` carrying
    //    the finished run's `BOSS_RUN_ID`.
    let mut stranded_test_bin = OwnedChild(
        Command::new("python3")
            .args(["-c", "import time; time.sleep(120)"])
            .current_dir(&output_base)
            .stdin(Stdio::null())
            .env("BOSS_RUN_ID", &finished_run.id)
            .spawn()
            .expect("spawn stranded test binary in bazel output base"),
    );

    let cube_listing = vec![cube_ws(
        "mono-agent-bazel",
        &ws_path,
        "free",
        None,
        Some(&finished_run.id),
    )];
    let live_states = LiveWorkerStateRegistry::new();
    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let table = SystemWorkspaceProcessTable;

    let outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::LogOnly),
        &options,
    );

    assert!(
        !outcome
            .process_candidates
            .iter()
            .any(|c| c.process.pid == bazel_server.pid()),
        "warm Bazel server must never be selected: {:?}",
        outcome.process_candidates
    );
    assert!(bazel_server.is_alive(), "resident bazel server must stay alive");
    assert!(
        outcome.killed_pids.contains(&stranded_test_bin.pid()),
        "stranded test binary carrying finished BOSS_RUN_ID should be reaped, got {:?}",
        outcome
    );
    assert!(stranded_test_bin.exited_within(Duration::from_secs(5)));
}

/// Requirement 3d: Original incident shape — a `( while :; do … done ) &`
/// subshell from a non-interactive `zsh`, re-parented to `launchd` (`ppid == 1`),
/// whose `cwd` moved to `.removing-<workspace>` when Cube staged the workspace
/// for removal (including when `<workspace>` itself has been re-minted for a
/// new live worker).
#[test]
fn reparented_zsh_subshell_loop_in_staged_removing_workspace_is_selected_and_reaped() {
    let logs = log_capture::install();
    let (_db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let orig_ws = pool_root.join("mono-agent-549");
    let staged_ws = pool_root.join(".removing-mono-agent-549");
    std::fs::create_dir_all(&orig_ws).unwrap();

    // Start the `( while :; do sleep 1; done ) &` subshell inside `mono-agent-549`
    // from non-interactive `zsh` so it re-parents to pid 1, then rename the
    // workspace to `.removing-mono-agent-549` exactly as Cube's pool trim does.
    let (loop_pid, _guard) = spawn_reparented_shell_loop(&orig_ws);
    assert!(pid_alive(loop_pid), "subshell loop must be running");
    std::fs::rename(&orig_ws, &staged_ws).expect("rename workspace to .removing-mono-agent-549");

    // Re-mint `mono-agent-549` for a brand-new live worker (`mono#3906` case):
    // `.removing-mono-agent-549` must STILL have its orphaned loop selected,
    // while the re-minted `mono-agent-549` and its scratch tree stay protected!
    std::fs::create_dir_all(&orig_ws).unwrap();
    let (_reminted_scratch, reminted_marker) = create_scratch_tree_with_marker(&claude_tmp, &orig_ws);
    let mut new_worker_shell = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(&orig_ws)
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn re-minted worker shell"),
    );
    let (new_exec, _new_run_row) = start_worker_execution(
        &db,
        "reminted-holder",
        "lease-549-new",
        "mono-agent-549",
        &orig_ws,
        new_worker_shell.pid(),
    );

    let live_states = LiveWorkerStateRegistry::new();
    register_live_slot(&live_states, 1, &new_exec, new_worker_shell.pid());
    let cube_listing = vec![cube_ws(
        "mono-agent-549",
        &orig_ws,
        "leased",
        Some("lease-549-new"),
        None,
    )];
    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let table = SystemWorkspaceProcessTable;

    // 1. `log-only` selects the re-parented `zsh` loop in `.removing-mono-agent-549`,
    //    logs every required field, and leaves it alive.
    logs.lock().clear();
    let log_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::LogOnly, ReaperMode::LogOnly),
        &options,
    );
    assert!(
        log_outcome
            .process_candidates
            .iter()
            .any(|c| c.process.pid == loop_pid && c.workspace == "mono-agent-549"),
        "expected loop pid {loop_pid} in `.removing-mono-agent-549` to be selected, got {:?}",
        log_outcome.process_candidates
    );
    assert!(
        !log_outcome
            .process_candidates
            .iter()
            .any(|c| c.process.pid == new_worker_shell.pid()),
        "re-minted workspace holder must not be selected"
    );
    assert!(
        log_outcome.scratch_candidates.is_empty(),
        "re-minted workspace scratch tree must not be selected: {:?}",
        log_outcome.scratch_candidates
    );
    assert!(pid_alive(loop_pid), "log-only mode must not kill the zsh loop");

    let text = String::from_utf8_lossy(&logs.lock()).into_owned();
    assert!(
        text.contains(&format!("pid={loop_pid}"))
            && text.contains(".removing-mono-agent-549")
            && text.contains("workspace=mono-agent-549")
            && text.contains("action=\"would_kill\""),
        "unexpected log-only output:\n{text}"
    );

    // 2. `enforce` kills the `.removing-mono-agent-549` loop and its `sleep`
    //    child while keeping the re-minted worker and its scratch tree alive.
    let enforce_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert!(
        enforce_outcome.killed_pids.contains(&loop_pid),
        "expected loop pid {loop_pid} in killed_pids {:?}",
        enforce_outcome.killed_pids
    );
    assert!(wait_until_dead(loop_pid, Duration::from_secs(5)));
    assert!(new_worker_shell.is_alive(), "re-minted worker shell must survive");
    assert!(reminted_marker.exists(), "re-minted scratch tree must survive");
}

/// Separate controls test: for a staged `.removing-<id>` workspace (not
/// re-minted), process killing can be enforced (`Enforce`) while scratch-tree
/// deletion remains `LogOnly` (kills orphan inside scratch tree, logs
/// `would_delete`, keeps directory on disk), and when scratch-tree deletion is
/// later flipped to `Enforce` it deletes an unoccupied scratch tree while
/// refusing to delete one still occupied under `process_mode = LogOnly`.
#[test]
fn process_killing_and_scratch_deletion_can_be_enforced_independently() {
    let logs = log_capture::install();
    let (_db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let orig_ws = std::fs::canonicalize(&pool_root).unwrap().join("mono-agent-removed");
    let staged_ws = pool_root.join(".removing-mono-agent-removed");
    std::fs::create_dir_all(&staged_ws).unwrap();
    let (scratch_root, scratch_marker) = create_scratch_tree_with_marker(&claude_tmp, &orig_ws);

    let mut scratch_occupant = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(scratch_marker.parent().unwrap())
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn orphan sleeper in staged removal scratch tree"),
    );

    let cube_listing: Vec<CubeWorkspaceStatus> = Vec::new();
    let live_states = LiveWorkerStateRegistry::new();
    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let table = SystemWorkspaceProcessTable;

    // 1. `Off` + `Off` neither scans nor logs.
    let off_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Off, ReaperMode::Off),
        &options,
    );
    assert!(off_outcome.process_candidates.is_empty());
    assert!(off_outcome.scratch_candidates.is_empty());
    assert!(scratch_occupant.is_alive());

    // 2. `process_mode = LogOnly`, `scratch_mode = Enforce`: occupant is logged
    //    but NOT killed, so scratch-tree deletion MUST refuse (`skipped_occupied`)!
    let occupied_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::LogOnly, ReaperMode::Enforce),
        &options,
    );
    assert_eq!(occupied_outcome.process_candidates.len(), 1);
    assert_eq!(
        occupied_outcome.skipped_occupied_scratch_paths,
        vec![scratch_root.clone()]
    );
    assert!(occupied_outcome.deleted_scratch_paths.is_empty());
    assert!(scratch_marker.exists(), "occupied scratch tree must not be deleted");

    // 3. `process_mode = Enforce`, `scratch_mode = LogOnly`:
    //    Orphan process inside the `.removing-*` scratch tree is killed, while
    //    the scratch tree is logged with `would_delete` and kept on disk!
    logs.lock().clear();
    let kill_only_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::LogOnly),
        &options,
    );
    assert_eq!(kill_only_outcome.killed_pids, vec![scratch_occupant.pid()]);
    assert!(scratch_occupant.exited_within(Duration::from_secs(5)));
    assert_eq!(kill_only_outcome.scratch_candidates.len(), 1);
    assert!(kill_only_outcome.deleted_scratch_paths.is_empty());
    assert!(
        scratch_marker.exists(),
        "scratch_mode=LogOnly must not delete scratch tree"
    );
    let text = String::from_utf8_lossy(&logs.lock()).into_owned();
    assert!(
        text.contains("action=\"would_delete\"") && text.contains("workspace=mono-agent-removed"),
        "expected would_delete log for scratch tree, got:\n{text}"
    );

    // 4. `process_mode = Enforce`, `scratch_mode = Enforce`:
    //    Unoccupied scratch tree of the staged removal workspace is now deleted.
    let delete_outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert_eq!(delete_outcome.deleted_scratch_paths, vec![scratch_root.clone()]);
    assert!(
        !scratch_root.exists(),
        "staged removal unoccupied scratch tree must be deleted"
    );
}

/// Unattributed processes in a registered free workspace (for example Cube's
/// `jj status`, a human shell, or an editor) and the free workspace's scratch
/// tree must survive `enforce` mode; only processes with positive run ownership
/// (`BOSS_RUN_ID`) for a finished run are signalled.
#[test]
fn unattributed_process_and_scratch_tree_in_free_workspace_survive_enforce_mode() {
    let logs = log_capture::install();
    let (_db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let ws_free = pool_root.join("mono-agent-free");
    std::fs::create_dir_all(&ws_free).unwrap();
    let (_scratch_root, scratch_marker) = create_scratch_tree_with_marker(&claude_tmp, &ws_free);

    let (finished_run, finished_run_row) = start_worker_execution(
        &db,
        "prev-free-owner",
        "lease-free-prev",
        "mono-agent-free",
        &ws_free,
        dead_pid(),
    );
    let finished_run = finish_and_release_execution(&db, &finished_run.id, &finished_run_row.id, "lease-free-prev");

    let mut unattributed_in_ws = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(&ws_free)
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .env_remove("BOSS_SPAWN_TOKEN")
            .spawn()
            .expect("spawn unattributed process in free workspace"),
    );
    let mut unattributed_in_scratch = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(scratch_marker.parent().unwrap())
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .env_remove("BOSS_SPAWN_TOKEN")
            .spawn()
            .expect("spawn unattributed process in free scratch tree"),
    );
    let owned_orphan = spawn_escaped(Escape::Nohup, &ws_free, Some(&finished_run.id));

    let cube_listing = vec![cube_ws(
        "mono-agent-free",
        &ws_free,
        "free",
        None,
        Some(&finished_run.id),
    )];
    let live_states = LiveWorkerStateRegistry::new();
    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let table = SystemWorkspaceProcessTable;

    logs.lock().clear();
    let outcome = scan_and_act(
        &db,
        &cube_listing,
        &live_states,
        &table,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );

    assert!(
        unattributed_in_ws.is_alive(),
        "unattributed process in free workspace must survive enforce mode"
    );
    assert!(
        unattributed_in_scratch.is_alive(),
        "unattributed process in free workspace scratch tree must survive enforce mode"
    );
    assert!(
        scratch_marker.exists(),
        "free workspace scratch tree must not be deleted on free state alone"
    );
    assert!(
        outcome.scratch_candidates.is_empty(),
        "free workspace scratch tree must not be a deletion candidate: {:?}",
        outcome.scratch_candidates
    );
    assert!(
        !outcome.killed_pids.contains(&unattributed_in_ws.pid())
            && !outcome.killed_pids.contains(&unattributed_in_scratch.pid()),
        "unattributed processes must not be signalled: {:?}",
        outcome.killed_pids
    );
    let observed_pids: Vec<i32> = outcome
        .observed_unattributed_processes
        .iter()
        .map(|c| c.process.pid)
        .collect();
    assert!(
        observed_pids.contains(&unattributed_in_ws.pid()) && observed_pids.contains(&unattributed_in_scratch.pid()),
        "expected unattributed processes to be reported, got {observed_pids:?}"
    );
    let text = String::from_utf8_lossy(&logs.lock()).into_owned();
    assert!(
        text.contains("action=\"observed_unattributed\""),
        "expected observed_unattributed log entry, got:\n{text}"
    );

    assert_eq!(outcome.killed_pids, vec![owned_orphan.pid()]);
    assert!(
        owned_orphan.exited_within(Duration::from_secs(5)),
        "positively-owned finished-run orphan must still be killed"
    );
}

#[test]
fn liveness_query_error_fails_closed_and_treats_worker_pid_as_alive() {
    let (db_dir, db) = open_db();
    let sandbox = tempfile::TempDir::new().unwrap();
    let pool_root = sandbox.path().join("pool");
    let claude_tmp = sandbox.path().join("claude-tmp");
    let registry_dir = sandbox.path().join("proc-reg");
    let staged_ws = pool_root.join(".removing-mono-agent-err");
    std::fs::create_dir_all(&staged_ws).unwrap();
    std::fs::create_dir_all(&claude_tmp).unwrap();

    let mut occupant = OwnedChild(
        Command::new("sleep")
            .arg("120")
            .current_dir(&staged_ws)
            .stdin(Stdio::null())
            .env_remove("BOSS_RUN_ID")
            .spawn()
            .expect("spawn staged occupant"),
    );

    // Corrupt only `work_runs` so `list_recent_terminal_execution_refs_with_local_shell_pid`
    // and `latest_local_shell_pid_for_execution` fail with a SQLite error.
    let conn = rusqlite::Connection::open(db_dir.path().join("state.db")).unwrap();
    conn.execute_batch("DROP TABLE work_runs;").unwrap();
    drop(conn);

    assert!(
        recorded_worker_pid_still_alive(&db, "exec_any", &HashMap::new(), &HashMap::new()),
        "a DB error looking up recorded worker pid must fail closed (return true)"
    );

    let options = test_options(&claude_tmp, &registry_dir, vec![pool_root.clone()]);
    let outcome = scan_and_act(
        &db,
        &[],
        &LiveWorkerStateRegistry::new(),
        &SystemWorkspaceProcessTable,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert!(outcome.process_candidates.is_empty());
    assert!(outcome.killed_pids.is_empty());
    assert!(
        occupant.is_alive(),
        "liveness query error must fail closed without signalling"
    );
}

#[test]
fn delegated_cleanup_counts_unreadable_signalled_pids_as_survivors() {
    let cleanup = boss_worker_processes::Cleanup::builder()
        .terminated(vec![40, 41])
        .killed(vec![41, 42])
        .remaining(vec![43])
        .occupants(vec![])
        .unknown(vec![40, 42, 99])
        .owners(Default::default())
        .elapsed_ms(0)
        .build();
    let mut outcome = OrphanReaperOutcome::default();
    record_worker_process_enforce(&cleanup, "run", "ws", "finished run", |_| None, 0, &mut outcome);
    assert_eq!(outcome.surviving_pids, vec![40, 42, 43]);
    assert_eq!(outcome.killed_pids, vec![41]);
}

#[test]
fn failed_escalation_scan_and_uninspectable_snapshot_count_as_surviving() {
    struct FailingVerifyTable {
        cand: LiveProcess,
    }

    impl WorkspaceProcessTable for FailingVerifyTable {
        fn list(&self) -> std::io::Result<Vec<LiveProcess>> {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated escalation scan failure",
            ))
        }

        fn snapshot(&self, pid: i32) -> std::io::Result<LiveProcess> {
            if pid == self.cand.pid {
                Err(std::io::Error::from_raw_os_error(libc::EPERM))
            } else {
                Err(std::io::Error::from_raw_os_error(libc::ESRCH))
            }
        }

        fn signal(&self, _pid: i32, _signal: Signal) -> std::io::Result<()> {
            Ok(())
        }

        fn own_pid(&self) -> i32 {
            99999
        }
    }

    let logs = log_capture::install();
    let cand = LiveProcess {
        pid: 42424,
        ppid: 1,
        start_micros: 1_000_000,
        command: "stubborn".to_owned(),
        argv: vec!["stubborn".to_owned()],
        cwd: Some(PathBuf::from("/pool/.removing-ws")),
    };
    let table = FailingVerifyTable { cand: cand.clone() };
    let mut outcome = OrphanReaperOutcome {
        process_mode: ReaperMode::Enforce,
        scratch_mode: ReaperMode::Off,
        ..OrphanReaperOutcome::default()
    };

    logs.lock().clear();
    act_on_process_candidates(
        &table,
        ReaperMode::Enforce,
        Duration::ZERO,
        vec![ProcessCandidate {
            process: cand,
            age_secs: 10,
            run_id: "unattributed".to_owned(),
            workspace: "ws".to_owned(),
            reason: "staged removal".to_owned(),
        }],
        &mut outcome,
    );

    assert_eq!(outcome.surviving_pids, vec![42424]);
    assert!(
        outcome.killed_pids.is_empty(),
        "uninspectable survivor must not be logged as killed"
    );
    let text = String::from_utf8_lossy(&logs.lock()).into_owned();
    assert!(
        text.contains("escalation scan failed") && text.contains("action=\"survived\""),
        "expected logged escalation scan error and survived action, got:\n{text}"
    );
}

#[test]
fn non_local_execution_is_never_selected_on_engine_host() {
    let (_db_dir, db) = open_db();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "remote-chore");
    let exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let (_exec, run_row) = db
        .start_execution_run_on_host(
            &exec.id,
            "worker",
            "mono",
            "remote-lease",
            "remote-ws",
            "/tmp/remote-ws",
            "remote-linux-1",
        )
        .unwrap();
    let _ = finish_and_release_execution(&db, &exec.id, &run_row.id, "remote-lease");

    let sandbox = tempfile::TempDir::new().unwrap();
    let job = spawn_escaped(Escape::Nohup, sandbox.path(), Some(&exec.id));
    let options = test_options(
        &sandbox.path().join("claude-tmp"),
        &sandbox.path().join("proc-reg"),
        Vec::new(),
    );
    let outcome = scan_and_act(
        &db,
        &[],
        &LiveWorkerStateRegistry::new(),
        &SystemWorkspaceProcessTable,
        &OrphanReaperPolicy::fixed(ReaperMode::Enforce, ReaperMode::Enforce),
        &options,
    );
    assert!(outcome.process_candidates.is_empty());
    assert!(job.is_alive(), "remote-host execution ID must not be signalled locally");
}
