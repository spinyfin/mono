//! A job with a leased workspace, ready to capture window states.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use capture_protocol::plan::CapturePlan;
use capture_runner::command::Commands;
use capture_runner::driver::WindowHelper;
use capture_runner::ownership::{Identity, Journal, Lease, Phase, Record, now_ms};
use capture_runner::{Host, NativeHost};
use serde_json::{Value, json};
use workspace_procs::{SystemWorkspaceProcessTable, WorkspaceProcessTable};

pub fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

pub struct Job {
    _tmp: tempfile::TempDir,
    /// Its parent is the canonical temporary directory holding the job.
    pub workspace: PathBuf,
    pub journal: Journal,
    pub record: Record,
    pub host: NativeHost,
}

impl Job {
    /// `helper` of `None` selects `helper` beside the workspace. Signature verification is a
    /// stand-in: Bazel outputs carry no Developer ID.
    pub fn with_helper(helper: Option<PathBuf>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let journal = Journal::open(root.join("job")).unwrap();
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(journal.root.join("pool")).unwrap();
        script(&root.join("codesign"), "exit 0");
        let record = Record {
            version: 1,
            owner: "capture/test-job".into(),
            repo: "mono".into(),
            revision: "a".repeat(40),
            pool: journal.root.join("pool"),
            runtime: journal.root.join("runtime"),
            output: journal.root.join("output"),
            lease_requested: true,
            lease: Some(Lease {
                id: "lease".into(),
                workspace: workspace.clone(),
            }),
            output_roots: vec![],
            processes: vec![],
            reused_pids: vec![],
            supervisor: Identity::from(&SystemWorkspaceProcessTable.snapshot(std::process::id() as i32).unwrap()),
            launchd_labels: vec![],
            bundles: vec![],
            deadline_ms: now_ms() + 60_000,
            phase_deadline_ms: now_ms() + 60_000,
            heartbeat_ms: now_ms(),
            cleanup_deadline_ms: None,
            phase: Phase::Capturing,
            pending: String::new(),
            cleanup_progress: vec![],
            failure: None,
            cleanup_failure: None,
            command_sequence: 0,
            cleanup_retries: 0,
            bounds: Default::default(),
            overlay_applied: false,
            timeline: vec![],
        };
        let host = NativeHost {
            commands: Commands {
                helper: fs::canonicalize(env!("RUNNER_BIN")).unwrap(),
            },
            cube: "/bin/false".into(),
            bazel: "/bin/false".into(),
            jj: "/bin/false".into(),
            lsregister: "/bin/false".into(),
            bundle_tools: Default::default(),
            window: Some(WindowHelper {
                path: helper.unwrap_or_else(|| root.join("helper")),
                team_id: "ABCDE12345".into(),
                codesign: root.join("codesign"),
            }),
        };
        Self {
            _tmp: tmp,
            workspace,
            journal,
            record,
            host,
        }
    }

    /// Capture, then stop whatever is still owned.
    pub fn capture(&mut self, states: &[Value]) -> anyhow::Result<()> {
        let plan = json!({
            "version": 1,
            "build": {
                "targets": ["//app:app"],
                "artifacts": {"app": {"target": "//app:app", "kind": "executable", "path": "app"}},
            },
            "states": states,
        });
        let plan = CapturePlan::decode(&serde_json::to_vec(&plan).unwrap()).unwrap();
        self.journal.save(&self.record).unwrap();
        let result = self.host.capture(&self.journal, &mut self.record, &plan);
        self.record.cleanup_deadline_ms = Some(now_ms() + 10_000);
        self.host.stop(&self.journal, &mut self.record).unwrap();
        result
    }
}
