//! A worker's jj workspace registered with an isolated engine, and the `boss`
//! subprocess run inside it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use boss_client::BossClient;
use boss_engine::app::ServeOverrides;
use boss_engine_test_git::jj::JjRepo;
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus};
use common::boss_binary;
use harness::{TestEngine, create_chore, create_product};
use serde_json::Value;

use super::runtime::ScriptedCapture;

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct Fixture {
    pub runtime: Arc<ScriptedCapture>,
    /// The pushed commit on `main`.
    pub base: String,
    run_id: String,
    repo: JjRepo,
    engine: TestEngine,
    _temp: tempfile::TempDir,
}

#[derive(Debug)]
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    /// The JSON document printed on stdout.
    pub fn manifest(&self) -> Result<Value> {
        serde_json::from_str(&self.stdout).with_context(|| format!("stdout is not JSON: {self:?}"))
    }
}

pub struct Running(tokio::process::Child);

impl Running {
    pub fn interrupt(&self) -> Result<()> {
        let pid = self.0.id().context("boss already exited")?;
        let status = std::process::Command::new("/bin/kill")
            .args(["-INT", &pid.to_string()])
            .status()?;
        anyhow::ensure!(status.success(), "kill failed");
        Ok(())
    }

    pub async fn finish(self) -> Result<Run> {
        let output = self.0.wait_with_output().await?;
        Ok(Run {
            code: output.status.code().context("boss was killed by a signal")?,
            stdout: String::from_utf8(output.stdout)?,
            stderr: String::from_utf8(output.stderr)?,
        })
    }
}

impl Fixture {
    pub async fn new() -> Result<Self> {
        let runtime = Arc::new(ScriptedCapture::default());
        let engine = TestEngine::spawn_with(ServeOverrides {
            capture_runtime: Some(runtime.clone()),
            ..Default::default()
        })
        .await?;
        let mut client = BossClient::connect_socket(engine.socket_str()).await?;
        let product = create_product(&mut client, "Boss").await?;
        let chore = create_chore(&mut client, &product.id, "Capture").await?;
        let execution = engine.db()?.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )?;

        let temp = tempfile::tempdir()?;
        let repo = JjRepo::with_origin(temp.path());
        let worker = &repo.worker;
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(worker.join(name), format!("{}\n", &name[..1]))?;
        }
        JjRepo::run(worker, &["config", "set", "--repo", "user.name", "Capture test"]);
        JjRepo::run(
            worker,
            &["config", "set", "--repo", "user.email", "capture@example.invalid"],
        );
        JjRepo::run(worker, &["commit", "-m", "Files"]);
        JjRepo::run(worker, &["bookmark", "set", "main", "-r", "@-"]);
        JjRepo::run(worker, &["git", "export"]);
        JjRepo::run(worker, &["git", "fetch"]);
        // The remote now names the product's repository; nothing contacts it.
        JjRepo::run(
            worker,
            &["git", "remote", "set-url", "origin", "git@github.com:test/boss.git"],
        );
        let base = JjRepo::run(worker, &["log", "--no-graph", "-r", "main", "-T", "commit_id"]);

        let workspace = std::fs::canonicalize(worker)?;
        engine.db()?.start_execution_run(
            &execution.id,
            "agent",
            "repo",
            "lease",
            "workspace",
            workspace.to_str().context("workspace path is UTF-8")?,
        )?;
        engine.register_worker(std::process::id(), execution.id.clone());
        Ok(Self::builder()
            .runtime(runtime)
            .base(base.trim())
            .run_id(execution.id)
            .repo(repo)
            .engine(engine)
            .temp(temp)
            .build())
    }

    pub fn path(&self) -> PathBuf {
        std::fs::canonicalize(&self.repo.worker).expect("workspace exists")
    }

    pub fn jj(&self, args: &[&str]) -> String {
        JjRepo::run(&self.repo.worker, args)
    }

    /// Move the working copy onto an unpushed commit that adds a submodule
    /// entry, built in this fixture's own git store.
    pub fn check_out_submodule(&self) -> Result<()> {
        let store = std::fs::canonicalize(self.repo.repo.join(".jj/repo/store/git"))?;
        let git = |args: &[&str], stdin: &str| -> Result<String> {
            use std::io::Write as _;
            let mut child = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&store)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Capture test")
                .env("GIT_AUTHOR_EMAIL", "capture@example.invalid")
                .env("GIT_COMMITTER_NAME", "Capture test")
                .env("GIT_COMMITTER_EMAIL", "capture@example.invalid")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            child.stdin.take().context("piped stdin")?.write_all(stdin.as_bytes())?;
            let output = child.wait_with_output()?;
            anyhow::ensure!(output.status.success(), "git {args:?} failed");
            Ok(String::from_utf8(output.stdout)?.trim().to_owned())
        };
        let files = git(&["ls-tree", &self.base], "")?;
        let tree = git(&["mktree"], &format!("{files}\n160000 commit {}\tsub\n", self.base))?;
        let commit = git(&["commit-tree", &tree, "-p", &self.base, "-m", "Submodule"], "")?;
        git(&["update-ref", "refs/heads/submodule", &commit], "")?;
        self.jj(&["git", "import"]);
        self.jj(&["new", &commit]);
        Ok(())
    }

    /// Publish this run's branch at the base commit.
    pub fn push_run_branch(&self) {
        let branch = format!("boss/{}", self.run_id);
        self.jj(&["bookmark", "create", &branch, "-r", &self.base]);
        self.jj(&["git", "export"]);
        // Fetching needs a reachable remote for a moment.
        let store = std::fs::canonicalize(self.repo.repo.join(".jj/repo/store/git")).expect("store exists");
        let url = |url: &Path| url.to_str().expect("UTF-8 path").to_owned();
        self.jj(&["git", "remote", "set-url", "origin", &url(&store)]);
        self.jj(&["git", "fetch"]);
        self.jj(&["git", "remote", "set-url", "origin", "git@github.com:test/boss.git"]);
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(boss_binary());
        command
            .args([
                "--json",
                "--no-input",
                "--no-autostart",
                "--socket-path",
                self.engine.socket_str(),
            ])
            .args(args)
            .current_dir(&self.repo.worker)
            .env("BOSS_RUN_ID", &self.run_id)
            .env("BOSS_JJ_BIN", JjRepo::binary())
            .env("BOSS_CAPTURE_LOCAL_RUNNER", self.repo.worker.join("no-runner.json"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    pub fn spawn(&self, args: &[&str]) -> Result<Running> {
        Ok(Running(self.command(args).spawn()?))
    }

    pub async fn boss(&self, args: &[&str]) -> Result<Run> {
        self.spawn(args)?.finish().await
    }

    pub async fn boss_without_run_id(&self, args: &[&str]) -> Result<Run> {
        let mut command = self.command(args);
        command.env_remove("BOSS_RUN_ID");
        Running(command.spawn()?).finish().await
    }
}
