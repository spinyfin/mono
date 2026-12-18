//! Cached Bazel outputs and direct, isolated capture of each state.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use capture_protocol::plan::{Argument, ArtifactKind, Capture, CapturePlan, Command, Root};

use crate::command::Spec;
use crate::driver::Shot;
use crate::ownership::{Journal, Record, now_ms};
use crate::{Host, NativeHost};

/// Resolve without allowing an existing symlink ancestor to escape the root.
pub fn confined(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(capture_protocol::plan::relative_path(relative), "invalid relative path");
    let root = fs::canonicalize(root)?;
    let path = root.join(relative);
    let mut ancestor = path.as_path();
    while !ancestor.try_exists()? {
        ancestor = ancestor.parent().context("path has no existing ancestor")?;
    }
    ensure!(
        fs::canonicalize(ancestor)?.starts_with(&root),
        "path escapes owned root"
    );
    Ok(path)
}

impl NativeHost {
    fn build_artifacts(&self, journal: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()> {
        let workspace = record.lease.as_ref().context("missing lease")?.workspace.clone();
        let output_base = self.command(
            journal,
            record,
            Spec::new(&self.bazel, &workspace, &["info", "output_base"]),
        )?;
        let output_base = fs::canonicalize(output_base.trim()).context("Bazel output base is not readable")?;
        record.output_roots.push(output_base);
        journal.before(record, "build in recorded output base")?;
        let mut build = Spec::new(&self.bazel, &workspace, &["build"]);
        build.args.extend(plan.build.argv.clone());
        build.args.extend(plan.build.targets.clone());
        self.command(journal, record, build)?;
        // Download only launch artifacts at top level. Repository and host
        // executor/cache configuration remain untouched for both invocations.
        let mut materialize = Spec::new(
            &self.bazel,
            &workspace,
            &["build", "--remote_download_outputs=toplevel"],
        );
        materialize.args.extend(plan.build.argv.clone());
        materialize
            .args
            .extend(plan.build.artifacts.values().map(|a| a.target.clone()));
        self.command(journal, record, materialize)?;
        let artifacts = record.runtime.join("artifacts");
        journal.before(record, "create artifact staging")?;
        fs::create_dir_all(&artifacts)?;
        for (name, artifact) in &plan.build.artifacts {
            let mut query = Spec::new(&self.bazel, &workspace, &["cquery", &artifact.target, "--output=files"]);
            query.args.extend(plan.build.argv.clone());
            let files = self.command(journal, record, query)?;
            let paths: Vec<_> = files
                .lines()
                .filter(|p| !p.is_empty())
                .map(|p| workspace.join(p))
                .collect();
            let candidates: Vec<_> = paths
                .iter()
                .filter(|p| match artifact.kind {
                    ArtifactKind::AppBundle => p.extension().is_some_and(|ext| ext == "zip"),
                    ArtifactKind::Executable => p.ends_with(&artifact.path),
                })
                .collect();
            ensure!(
                candidates.len() == 1,
                "target {} must declare one matching launch output: {files}",
                artifact.target
            );
            let source = fs::canonicalize(candidates[0]).context("launch output was not materialized")?;
            let destination = artifacts.join(name);
            match artifact.kind {
                ArtifactKind::AppBundle => {
                    ensure!(cfg!(target_os = "macos"), "app bundles require macOS");
                    let bundle = destination.join(&artifact.path);
                    record.bundles.push(bundle.clone());
                    journal.before(record, "stage recorded app bundle")?;
                    fs::create_dir_all(&destination)?;
                    let listing = self.command(
                        journal,
                        record,
                        Spec::new(
                            self.bundle_tools.unzip.clone(),
                            &workspace,
                            &["-Z1", source.to_str().context("non-UTF8 output")?],
                        ),
                    )?;
                    for entry in listing.lines() {
                        let entry = entry.trim_end_matches('/');
                        ensure!(capture_protocol::plan::relative_path(entry), "unsafe archive entry");
                        ensure!(
                            entry == artifact.path || entry.starts_with(&format!("{}/", artifact.path)),
                            "undeclared archive root"
                        );
                    }
                    self.command(
                        journal,
                        record,
                        Spec::new(
                            self.bundle_tools.ditto.clone(),
                            &workspace,
                            &[
                                "-x",
                                "-k",
                                source.to_str().context("non-UTF8 output")?,
                                destination.to_str().context("non-UTF8 stage")?,
                            ],
                        ),
                    )?;
                    let staged = confined(&destination, &artifact.path)?;
                    ensure!(staged.join("Contents/Info.plist").is_file(), "invalid app bundle");
                    self.command(
                        journal,
                        record,
                        Spec::new(
                            self.bundle_tools.codesign.clone(),
                            &workspace,
                            &[
                                "--verify",
                                "--deep",
                                "--strict",
                                staged.to_str().context("non-UTF8 bundle")?,
                            ],
                        ),
                    )?;
                }
                ArtifactKind::Executable => {
                    journal.before(record, "stage executable and runfiles")?;
                    fs::create_dir_all(&destination)?;
                    let target = destination.join(&artifact.path);
                    fs::create_dir_all(target.parent().context("artifact parent")?)?;
                    fs::copy(&source, &target)?;
                    // Bazel declares the executable; its adjacent runfiles tree
                    // is retained infrastructure in the leased output base.
                    let runfiles = PathBuf::from(format!("{}.runfiles", source.display()));
                    if runfiles.try_exists()? {
                        std::os::unix::fs::symlink(runfiles, PathBuf::from(format!("{}.runfiles", target.display())))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn capture_states(&self, journal: &Journal, record: &mut Record, plan: &CapturePlan) -> Result<()> {
        ensure!(plan.fixtures.is_empty(), "fixture adapters are not installed");
        let workspace = record.lease.as_ref().context("missing lease")?.workspace.clone();
        journal.before(record, "create private capture roots")?;
        fs::create_dir_all(&record.output)?;
        fs::create_dir_all(record.runtime.join("scratch"))?;
        fs::create_dir_all(record.runtime.join("home"))?;
        // The bound covers the whole phase; each state also has its own. Read it
        // before helper verification narrows the deadline for itself.
        let capture_deadline = record.phase_deadline_ms;
        if plan
            .states
            .iter()
            .any(|state| matches!(state.capture, Capture::Window { .. }))
        {
            self.verify_window_helper(journal, record)?;
        }
        // An app kept running because the next state reuses it.
        let mut running = None;
        for (index, state) in plan.states.iter().enumerate() {
            record.phase_deadline_ms = capture_deadline.min(now_ms().saturating_add(state.timeout_ms));
            journal.before(record, &format!("capture {}", state.name))?;
            let app = launch_spec(record, &workspace, &state.app)?;
            let output = confined(&record.output, &state.output_png)?;
            ensure!(!output.try_exists()?, "capture output already exists");
            fs::create_dir_all(output.parent().context("PNG parent")?)?;
            match &state.capture {
                Capture::AppProduced => {
                    self.command(journal, record, app)?;
                    validate_png(&confined(&record.output, &state.output_png)?)?;
                }
                Capture::Window { driver, window } => {
                    let driver = launch_spec(record, &workspace, driver)?;
                    let mut app = match running.take() {
                        Some(app) => app,
                        None => {
                            ensure!(now_ms() < Self::deadline(record), "job deadline expired before effect");
                            self.commands.start(journal, record, app)?
                        }
                    };
                    let shot = Shot {
                        state: &state.name,
                        driver,
                        window,
                        output: &output,
                    };
                    self.capture_window(journal, record, &mut app, shot)?;
                    // Dropping the app terminates it.
                    if plan.states.get(index + 1).is_some_and(|next| next.reuse_previous_app) {
                        running = Some(app);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Resolve a plan command inside the job's owned roots, with a private
/// environment that reaches no production state.
fn launch_spec(record: &Record, workspace: &Path, command: &Command) -> Result<Spec> {
    let resolve = |arg: &Argument| -> Result<String> {
        match arg {
            Argument::Literal { value } => Ok(value.clone()),
            Argument::Path { root, path } => {
                let base = match root {
                    Root::Workspace => workspace.to_path_buf(),
                    Root::Artifacts => record.runtime.join("artifacts"),
                    Root::Scratch => record.runtime.join("scratch"),
                    Root::Output => record.output.clone(),
                };
                Ok(confined(&base, path)?.to_string_lossy().into_owned())
            }
            Argument::FixtureSocket { .. } => bail!("fixture adapter unavailable"),
        }
    };
    let cwd = if command.cwd == "." {
        workspace.to_path_buf()
    } else {
        confined(workspace, &command.cwd)?
    };
    let runtime = |name: &str| record.runtime.join(name).to_string_lossy().into_owned();
    let mut env = BTreeMap::from([
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), runtime("home")),
        ("TMPDIR".into(), runtime("scratch")),
        ("BOSS_SOCKET_PATH".into(), runtime("capture.sock")),
        ("BOSS_ENGINE_AUTOSTART".into(), "0".into()),
    ]);
    env.extend(command.env.clone());
    Ok(Spec {
        program: PathBuf::from(resolve(&command.executable)?),
        args: command.argv.iter().map(resolve).collect::<Result<Vec<_>>>()?,
        cwd,
        env,
    })
}

/// Width and height from a PNG's signature and leading header chunk.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let field = |at: usize| bytes[at..at + 4].try_into().ok().map(u32::from_be_bytes);
    Some((field(16)?, field(20)?))
}

/// The PNG's nonzero pixel width and height, from its header.
pub(crate) fn validate_png(path: &Path) -> Result<(u32, u32)> {
    let bytes = fs::read(path)?;
    let (width, height) = png_dimensions(&bytes).context("capture did not produce a PNG")?;
    ensure!(width != 0 && height != 0, "empty PNG dimensions");
    Ok((width, height))
}
impl Host for NativeHost {
    fn leases(&mut self, j: &Journal, r: &mut Record) -> Result<Vec<crate::ownership::Lease>> {
        self.owner_leases(j, r)
    }
    fn acquire(&mut self, j: &Journal, r: &mut Record) -> Result<crate::ownership::Lease> {
        self.acquire_lease(j, r)
    }
    fn position(&mut self, j: &Journal, r: &mut Record) -> Result<()> {
        self.position_source(j, r)
    }
    fn build(&mut self, j: &Journal, r: &mut Record, p: &CapturePlan) -> Result<()> {
        self.build_artifacts(j, r, p)
    }
    fn capture(&mut self, j: &Journal, r: &mut Record, p: &CapturePlan) -> Result<()> {
        self.capture_states(j, r, p)
    }
    fn stop(&mut self, j: &Journal, r: &mut Record) -> Result<()> {
        self.stop_processes(j, r)
    }
    fn unregister(&mut self, j: &Journal, r: &mut Record, p: &Path) -> Result<()> {
        self.unregister_bundle(j, r, p)
    }
    fn remove_runtime(&mut self, r: &Record) -> Result<()> {
        if r.runtime.try_exists()? {
            fs::remove_dir_all(&r.runtime)?;
        }
        ensure!(!r.runtime.try_exists()?, "runtime removal unverified");
        Ok(())
    }
    fn release(&mut self, j: &Journal, r: &mut Record, l: &crate::ownership::Lease) -> Result<()> {
        self.release_lease(j, r, l)
    }
    fn verify(&mut self, j: &Journal, r: &mut Record) -> Result<()> {
        self.verify_clean(j, r)
    }
}
