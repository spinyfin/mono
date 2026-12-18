//! A real stock-jj transaction held open across operation-history collection.
use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use workspace_procs::{LiveProcess, Signal, WorkspaceProcessTable};
use workspace_procs_testing::fake_process;

struct DelayedPublication {
    child: Option<Child>,
    release: PathBuf,
}

impl DelayedPublication {
    fn start(f: &Fixture) -> Self {
        let ready = f._dir.path().join("editor-ready");
        let release = f._dir.path().join("editor-release");
        let editor = f._dir.path().join("delayed-editor");
        // This is an editor invoked by stock jj after it loads its transaction,
        // not a wrapper around jj. The files let the test choose publication
        // order without depending on process scheduling or an arbitrary sleep.
        fs::write(
            &editor,
            "#!/bin/sh\nprintf 'delayed worker change\\n' > \"$1\"\n: > \"$CUBE_TEST_EDITOR_READY\"\nwhile [ ! -e \"$CUBE_TEST_EDITOR_RELEASE\" ]; do sleep 0.01; done\n",
        )
        .unwrap();
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
        let child = Command::new(&f.runner.binary)
            .args(["--ignore-working-copy", "describe", "-r", "feat"])
            .current_dir(&f.ws)
            .env("JJ_CONFIG", &f.runner.config)
            .env("JJ_EDITOR", &editor)
            .env("CUBE_TEST_EDITOR_READY", &ready)
            .env("CUBE_TEST_EDITOR_RELEASE", &release)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut delayed = Self {
            child: Some(child),
            release,
        };
        let started = Instant::now();
        while !ready.exists() {
            if let Some(status) = delayed.child.as_mut().unwrap().try_wait().unwrap() {
                let output = delayed.child.take().unwrap().wait_with_output().unwrap();
                panic!(
                    "jj exited before opening its editor: {status}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            assert!(started.elapsed() < Duration::from_secs(30), "editor did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        delayed
    }

    fn publish(mut self) -> Output {
        fs::write(&self.release, b"").unwrap();
        self.child.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for DelayedPublication {
    fn drop(&mut self) {
        // Release and reap even when a collector assertion fails.
        let _ = fs::write(&self.release, b"");
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

struct RacingProcesses<'a> {
    fixture: &'a Fixture,
    reads: AtomicUsize,
    delayed: Mutex<Option<DelayedPublication>>,
}

impl WorkspaceProcessTable for RacingProcesses<'_> {
    fn list(&self) -> std::io::Result<Vec<LiveProcess>> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst);
        if read == 1 {
            // The final under-gate process-table observation has captured an
            // empty list. A stock command starts before Cube uses that list.
            *self.delayed.lock().unwrap() = Some(DelayedPublication::start(self.fixture));
            return Ok(Vec::new());
        }
        Ok(self
            .delayed
            .lock()
            .unwrap()
            .as_ref()
            .map(|delayed| {
                let pid = delayed.child.as_ref().unwrap().id() as i32;
                vec![fake_process(pid, 1, "jj", self.fixture.ws.to_str())]
            })
            .unwrap_or_default())
    }

    fn snapshot(&self, _pid: i32) -> std::io::Result<LiveProcess> {
        panic!("collector must not need to signal the stock client")
    }

    fn signal(&self, _pid: i32, _signal: Signal) -> std::io::Result<()> {
        panic!("collector must not signal the stock client")
    }

    fn own_pid(&self) -> i32 {
        std::process::id() as i32
    }
}

#[test]
fn stock_jj_delayed_publication_keeps_valid_history_after_collection() {
    delayed_publication_across_collection(true);
}

#[test]
fn stock_jj_delayed_publication_preserves_the_worker_bookmark() {
    delayed_publication_across_collection(false);
}

fn delayed_publication_across_collection(age_history: bool) {
    let (f, database) = staged_fixture();
    let original = staged_head_id(&f).trim().to_owned();
    let runner = Hooked::new(&f);
    // Force the staged path on both supported jj releases.
    converge::seed_orphan_operations(&f);
    // Old files can be needed by a freshly started transaction. jj's default
    // two-week expiry is not a transaction-lifetime barrier.
    if age_history {
        let old = std::time::SystemTime::now() - Duration::from_secs(15 * 24 * 60 * 60);
        for directory in ["operations", "views"] {
            for entry in fs::read_dir(f.root.join(".jj/repo/op_store").join(directory)).unwrap() {
                fs::File::open(entry.unwrap().path())
                    .unwrap()
                    .set_modified(old)
                    .unwrap();
            }
        }
    }
    let processes = RacingProcesses {
        fixture: &f,
        reads: AtomicUsize::new(0),
        delayed: Mutex::new(None),
    };
    let result = converge::converge_collect(
        &f,
        &database,
        &runner,
        Duration::from_millis(100),
        crate::app::store_gc::Converge::new(&processes, false, 0),
    );
    let output = processes
        .delayed
        .into_inner()
        .unwrap()
        .expect("stock jj opened its editor")
        .publish();
    assert!(
        output.status.success(),
        "delayed publication failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = result.unwrap();
    eprintln!(
        "collection={:?}, original_retained={}",
        report.collection,
        f.root.join(".jj/repo/op_store/operations").join(&original).exists()
    );
    let log = f.runner.run(&RealCommandRunner::invocation(
        &f.ws,
        "jj",
        &["--ignore-working-copy", "op", "log", "--no-graph", "-T", "id"],
    ));
    assert!(
        log.is_ok(),
        "delayed publication left invalid operation history: {log:?}"
    );
    assert!(
        f.jj(
            &f.ws,
            &[
                "--ignore-working-copy",
                "log",
                "-r",
                "feat",
                "--no-graph",
                "-T",
                "description"
            ]
        )
        .contains("delayed worker change")
    );
    let conflicted = f.conflicted();
    assert!(
        conflicted.is_empty(),
        "cleanup introduced bookmark conflicts: {conflicted}"
    );
}
