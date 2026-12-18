//! What makes a published job runnable by a process other than its publisher,
//! and which capture modes this runner implements.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use capture_protocol::plan::{Capture, CapturePlan};
use serde::{Deserialize, Serialize};

use crate::command::Commands;
use crate::driver::WindowHelper;
use crate::ownership::{Identity, Journal, Phase, Record};
use crate::{Host, NativeHost};

pub const TOOLS_FILE: &str = "tools.json";
pub const PLAN_FILE: &str = "plan.json";
/// Present when the job carries a workspace overlay.
pub const SOURCE_DIR: &str = "source";

const LSREGISTER: &str =
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Capture modes installed in this runner.
pub const CAPTURE_MODES: &[&str] = &["app-produced-capture/1"];

/// The capture modes a plan requires from the installed runner.
pub fn required_modes(plan: &CapturePlan) -> Vec<&'static str> {
    let mut required = Vec::new();
    if !plan.fixtures.is_empty() {
        required.push("fixtures/1");
    }
    if plan.states.iter().any(|s| matches!(s.capture, Capture::AppProduced)) {
        required.push("app-produced-capture/1");
    }
    if plan.states.iter().any(|s| matches!(s.capture, Capture::Window { .. })) {
        required.push("window-capture/1");
    }
    if plan.states.iter().any(|s| s.reuse_previous_app) {
        required.push("app-reuse/1");
    }
    required
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tools {
    pub cube: PathBuf,
    pub bazel: PathBuf,
    pub jj: PathBuf,
    #[serde(default)]
    pub window: Option<WindowHelper>,
}

impl Tools {
    pub fn resolve(&self) -> Result<Self> {
        Ok(Self {
            cube: fs::canonicalize(&self.cube).context("resolve cube")?,
            bazel: fs::canonicalize(&self.bazel).context("resolve bazel")?,
            jj: fs::canonicalize(&self.jj).context("resolve jj")?,
            window: self.window.clone(),
        })
    }
}

/// The production host for a published job, using the current executable as
/// the gated exec helper.
pub fn native_host(journal: &Journal) -> Result<NativeHost> {
    let tools: Tools = serde_json::from_slice(&fs::read(journal.root.join(TOOLS_FILE))?)?;
    Ok(NativeHost {
        commands: Commands {
            helper: std::env::current_exe()?,
        },
        cube: tools.cube,
        bazel: tools.bazel,
        jj: tools.jj,
        bundle_tools: Default::default(),
        lsregister: LSREGISTER.into(),
        window: tools.window,
    })
}

/// Wait for a controller to publish `root` naming `me` as its supervisor, then
/// run it to a verified end. The controller spawns this process first so that
/// the identity is durable from the moment the job exists.
pub fn run_published<H: Host>(
    host: impl FnOnce(&Journal) -> Result<H>,
    root: &Path,
    me: &Identity,
    wait: Duration,
) -> Result<()> {
    let give_up = Instant::now() + wait;
    let owned = |record: &Record| -> Result<()> {
        ensure!(record.supervisor == *me, "job belongs to another supervisor");
        ensure!(
            record.phase == Phase::Preparing && !record.lease_requested,
            "job already started"
        );
        Ok(())
    };
    let (journal, _lock) = loop {
        if root.join("ownership.json").try_exists()? {
            let journal = Journal::existing(root)?;
            owned(&journal.load()?)?;
            // The publisher holds the lock until its rename is durable.
            if let Some(lock) = journal.try_lock()? {
                break (journal, lock);
            }
        }
        if Instant::now() >= give_up {
            bail!("job was not published to this supervisor");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut record = journal.load()?;
    owned(&record)?;
    let plan = CapturePlan::decode(&fs::read(journal.root.join(PLAN_FILE))?)?;
    crate::run(&mut host(&journal)?, &journal, &mut record, &plan)
}
