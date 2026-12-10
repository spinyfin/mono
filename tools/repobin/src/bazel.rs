use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::app::RepobinError;
use crate::build_env::repo_identity;
use crate::cache::cache_root_from_env;

const OUTPUT_BASE_ENV: &str = "REPOBIN_OUTPUT_BASE";
const NO_DEDICATED_OUTPUT_BASE_ENV: &str = "REPOBIN_NO_DEDICATED_OUTPUT_BASE";
const NO_DISPATCH_CACHE_ENV: &str = "REPOBIN_NO_DISPATCH_CACHE";
const DEDICATED_OUTPUT_BASE_DIR: &str = "bazel-output-base";
// Local dedicated-output-base idle only. CI never takes this path:
// `CI_BAZEL_STARTUP_FLAGS` is set, so `resolve_repobin_output_base` returns
// None and CI's `--max_idle_secs` from bazel-startup-flags.sh applies.
pub(crate) const DEDICATED_MAX_IDLE_SECS: &str = "--max_idle_secs=1800";

pub(crate) fn extra_bazel_startup_flags() -> Vec<String> {
    match std::env::var("CI_BAZEL_STARTUP_FLAGS") {
        Ok(val) if !val.trim().is_empty() => shell_words::split(&val).unwrap_or_default(),
        _ => vec![],
    }
}

pub(crate) fn extra_bazel_flags() -> Vec<String> {
    match std::env::var("REPOBIN_BAZEL_FLAGS") {
        Ok(val) if !val.trim().is_empty() => shell_words::split(&val).unwrap_or_default(),
        _ => vec![],
    }
}

/// Build-configuration flags (`--compilation_mode`, `--config`, `--define`, ...)
/// that apply to `build` and `cquery` only. `bazel query` does not register
/// them, so they are kept apart from [`extra_bazel_flags`], which is passed to
/// every command including `query`.
fn extra_bazel_build_flags() -> Vec<String> {
    match std::env::var("REPOBIN_BAZEL_BUILD_FLAGS") {
        Ok(val) if !val.trim().is_empty() => shell_words::split(&val).unwrap_or_default(),
        _ => vec![],
    }
}

pub(crate) fn default_build_flags() -> Vec<String> {
    let mut flags = vec!["--compilation_mode=opt".to_string()];
    flags.extend(extra_bazel_flags());
    flags.extend(extra_bazel_build_flags());
    flags
}

/// Resolve repobin's dedicated Bazel output base for cold-miss builds.
///
/// Local and worker checkouts run `bazel test` in each workspace's own output
/// base (usually `-c fastbuild`). Building repo tools in a dedicated per-repo
/// output base under the shared repobin cache root avoids queueing behind a busy
/// workspace Bazel server, avoids flipping either server's Skyframe analysis
/// cache between `fastbuild` and `opt`, and isolates unrelated repositories
/// (such as pinned foreign repos) from each other. Bazel's own `disk_cache`,
/// `repository_cache`, and remote cache/execution settings in `.bazelrc` stay
/// active.
///
/// Note on same-repo workspace switches: Bazel binds a single output base to
/// one workspace path at a time, so switching between two sibling workspaces of
/// the same repo on cache misses restarts the Bazel server for that output base.
/// Workspaces with identical tool inputs hit the content cache without invoking
/// Bazel at all, so the restart only occurs when sibling workspaces build
/// genuinely distinct tool revisions.
///
/// When `CI_BAZEL_STARTUP_FLAGS` is set, CI's `ci-env.sh` owns the single
/// per-agent Bazel daemon, `output_user_root` volume placement, and stale-lock
/// recovery, so we defer to `CI_BAZEL_STARTUP_FLAGS` unless
/// `REPOBIN_OUTPUT_BASE` is explicitly set.
pub(crate) fn resolve_repobin_output_base(
    cache_root: Option<&Path>,
    repo_root: &Path,
    explicit_output_base: Option<&Path>,
    disable_dedicated: bool,
    ci_startup_flags: &[String],
) -> Option<PathBuf> {
    if disable_dedicated {
        return None;
    }
    if let Some(explicit) = explicit_output_base.filter(|p| !p.as_os_str().is_empty()) {
        return Some(explicit.to_path_buf());
    }
    if !ci_startup_flags.is_empty() {
        return None;
    }
    cache_root.map(|root| root.join(DEDICATED_OUTPUT_BASE_DIR).join(repo_identity(repo_root)))
}

fn default_output_base_from_env(repo_root: &Path) -> Option<PathBuf> {
    let cache_root = if std::env::var_os(NO_DISPATCH_CACHE_ENV).is_some() {
        None
    } else {
        cache_root_from_env().ok()
    };
    let explicit = std::env::var_os(OUTPUT_BASE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let disable_dedicated = std::env::var_os(NO_DEDICATED_OUTPUT_BASE_ENV).is_some_and(|v| !v.is_empty());
    let ci_startup = extra_bazel_startup_flags();
    resolve_repobin_output_base(
        cache_root.as_deref(),
        repo_root,
        explicit.as_deref(),
        disable_dedicated,
        &ci_startup,
    )
}

const SLOW_BUILD_NOTICE: Duration = Duration::from_secs(3);
const STREAM_BUILD_OUTPUT: Duration = Duration::from_secs(10);

pub trait BazelAdapter {
    fn build(&self, repo_root: &Path, target: &str) -> Result<(), RepobinError>;
    fn resolve_executable(&self, repo_root: &Path, target: &str) -> Result<PathBuf, RepobinError>;
    fn resolve_source_files(&self, repo_root: &Path, target: &str) -> Result<Vec<PathBuf>, RepobinError>;

    fn build_flags(&self) -> Vec<String> {
        default_build_flags()
    }

    fn startup_flags(&self) -> Vec<String> {
        extra_bazel_startup_flags()
    }

    /// The Bazel output base shared by every build this adapter runs for
    /// `repo_root`, if any. Builds that share one are not independent: the
    /// caller must hold an output-base lock across build, resolve and publish.
    /// `None` means the output base is private to this invocation's daemon (CI).
    fn shared_output_base(&self, _repo_root: &Path) -> Option<PathBuf> {
        None
    }
}

#[derive(Debug, Clone)]
enum OutputBaseMode {
    FromEnv,
    #[cfg(test)]
    Fixed(Option<PathBuf>),
}

#[derive(Debug, Clone)]
pub struct RealBazel {
    verbose: bool,
    output_base_mode: OutputBaseMode,
}

impl RealBazel {
    pub fn new(verbose: bool) -> Self {
        Self {
            verbose,
            output_base_mode: OutputBaseMode::FromEnv,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_output_base(verbose: bool, output_base: Option<PathBuf>) -> Self {
        Self {
            verbose,
            output_base_mode: OutputBaseMode::Fixed(output_base),
        }
    }

    fn output_base_for(&self, repo_root: &Path) -> Option<PathBuf> {
        match &self.output_base_mode {
            OutputBaseMode::FromEnv => default_output_base_from_env(repo_root),
            #[cfg(test)]
            OutputBaseMode::Fixed(ob) => ob.clone(),
        }
    }

    pub(crate) fn effective_startup_flags_for(&self, repo_root: &Path) -> Vec<String> {
        let mut flags = Vec::new();
        if let Some(output_base) = self.output_base_for(repo_root) {
            flags.push(format!("--output_base={}", output_base.display()));
            flags.push(DEDICATED_MAX_IDLE_SECS.to_string());
        }
        flags.extend(extra_bazel_startup_flags());
        flags
    }

    fn query_execution_root(&self, repo_root: &Path, target: &str) -> Result<PathBuf, RepobinError> {
        let output = Command::new("bazel")
            .args(self.effective_startup_flags_for(repo_root))
            .arg("info")
            .arg("--color=no")
            .arg("--curses=no")
            .arg("execution_root")
            .current_dir(repo_root)
            .output()
            .map_err(|source| RepobinError::SpawnBazel {
                action: "info".to_string(),
                source,
            })?;

        if !output.status.success() {
            return Err(RepobinError::BazelQueryFailed {
                target: target.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        let exec_root = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next_back()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if exec_root.is_empty() {
            return Err(RepobinError::BazelQueryFailed {
                target: target.to_string(),
                stderr: "bazel info execution_root returned empty output".to_string(),
            });
        }
        Ok(PathBuf::from(exec_root))
    }
}

impl BazelAdapter for RealBazel {
    fn build(&self, repo_root: &Path, target: &str) -> Result<(), RepobinError> {
        let output_base = self.output_base_for(repo_root);
        let mut command = Command::new("bazel");
        command
            .args(self.effective_startup_flags_for(repo_root))
            .args(build_args(
                target,
                output_base.is_some(),
                &extra_bazel_flags(),
                &extra_bazel_build_flags(),
            ))
            .current_dir(repo_root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn().map_err(|source| RepobinError::SpawnBazel {
            action: "build".to_string(),
            source,
        })?;

        let stdout = child.stdout.take().ok_or_else(|| RepobinError::SpawnBazel {
            action: "build".to_string(),
            source: io::Error::other("missing stdout pipe"),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| RepobinError::SpawnBazel {
            action: "build".to_string(),
            source: io::Error::other("missing stderr pipe"),
        })?;

        let (tx, rx) = mpsc::channel();
        let stdout_handle = spawn_reader(stdout, tx.clone());
        let stderr_handle = spawn_reader(stderr, tx);
        let started_at = Instant::now();
        let mut combined_output = Vec::new();
        let mut printed_notice = self.verbose;
        let mut streaming = self.verbose;
        let mut stderr_writer = io::stderr().lock();

        if self.verbose {
            writeln!(stderr_writer, "repobin: building {target}...").ok();
        }

        let status = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    combined_output.extend_from_slice(&chunk);
                    if streaming {
                        stderr_writer.write_all(&chunk).ok();
                        stderr_writer.flush().ok();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(status) = child.try_wait().map_err(|source| RepobinError::WaitBazel {
                        action: "build".to_string(),
                        source,
                    })? {
                        break status;
                    }
                }
            }

            if !printed_notice && started_at.elapsed() >= SLOW_BUILD_NOTICE {
                writeln!(stderr_writer, "repobin: building {target}...").ok();
                stderr_writer.flush().ok();
                printed_notice = true;
            }

            if !streaming && started_at.elapsed() >= STREAM_BUILD_OUTPUT {
                writeln!(stderr_writer, "repobin: build still running; streaming Bazel output...").ok();
                if !combined_output.is_empty() {
                    stderr_writer.write_all(&combined_output).ok();
                }
                stderr_writer.flush().ok();
                streaming = true;
            }

            if let Some(status) = child.try_wait().map_err(|source| RepobinError::WaitBazel {
                action: "build".to_string(),
                source,
            })? {
                break status;
            }
        };

        while let Ok(chunk) = rx.try_recv() {
            combined_output.extend_from_slice(&chunk);
            if streaming {
                stderr_writer.write_all(&chunk).ok();
            }
        }

        stdout_handle
            .join()
            .expect("stdout reader thread")
            .map_err(|source| RepobinError::ReadBazelOutput {
                action: "build".to_string(),
                source,
            })?;
        stderr_handle
            .join()
            .expect("stderr reader thread")
            .map_err(|source| RepobinError::ReadBazelOutput {
                action: "build".to_string(),
                source,
            })?;

        if status.success() {
            return Ok(());
        }

        if !streaming && !combined_output.is_empty() {
            stderr_writer.write_all(&combined_output).ok();
            stderr_writer.flush().ok();
        }

        Err(RepobinError::BazelBuildFailed {
            target: target.to_string(),
            status: status.code(),
        })
    }

    fn resolve_executable(&self, repo_root: &Path, target: &str) -> Result<PathBuf, RepobinError> {
        let output = Command::new("bazel")
            .args(self.effective_startup_flags_for(repo_root))
            .args(cquery_args(target, &extra_bazel_flags(), &extra_bazel_build_flags()))
            .current_dir(repo_root)
            .output()
            .map_err(|source| RepobinError::SpawnBazel {
                action: "cquery".to_string(),
                source,
            })?;

        if !output.status.success() {
            return Err(RepobinError::BazelQueryFailed {
                target: target.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        let raw = String::from_utf8_lossy(&output.stdout)
            .trim()
            .trim_matches('"')
            .to_string();
        if raw.is_empty() {
            return Err(RepobinError::TargetNotExecutable {
                target: target.to_string(),
            });
        }

        let path = PathBuf::from(&raw);
        if path.is_absolute() {
            return validate_executable(path, target);
        }

        if let Some(output_base) = self.output_base_for(repo_root) {
            // In Bzlmod workspaces execution_root is `<output_base>/execroot/_main`.
            // Check it directly before spawning `bazel info execution_root`.
            let bzlmod_candidate = output_base.join("execroot/_main").join(&path);
            if bzlmod_candidate.is_file() {
                return validate_executable(bzlmod_candidate, target);
            }
            let exec_root = self.query_execution_root(repo_root, target)?;
            return validate_executable(exec_root.join(path), target);
        }

        let repo_candidate = repo_root.join(&path);
        if repo_candidate.is_file() {
            return validate_executable(repo_candidate, target);
        }
        if let Ok(exec_root) = self.query_execution_root(repo_root, target) {
            let exec_candidate = exec_root.join(&path);
            if exec_candidate.is_file() {
                return validate_executable(exec_candidate, target);
            }
        }
        validate_executable(repo_candidate, target)
    }

    fn shared_output_base(&self, repo_root: &Path) -> Option<PathBuf> {
        self.output_base_for(repo_root)
    }

    fn resolve_source_files(&self, repo_root: &Path, target: &str) -> Result<Vec<PathBuf>, RepobinError> {
        // Witness the full workspace-local build-input closure so the dispatch
        // cache invalidates whenever anything bazel keys on changes:
        //   - `kind('source file', deps(...))` — first-party sources, and
        //   - `buildfiles(deps(...))` — the BUILD.bazel / *.bzl files that define
        //     those targets, so a registration change made purely in a dependency
        //     package's BUILD.bazel (e.g. adding a check crate to a bundle's deps)
        //     is still caught.
        // `filter('^//', ...)` keeps it workspace-local, avoiding the thousands of
        // third-party crate files under external repositories (`@repo//...`),
        // which are covered by MODULE.bazel / MODULE.bazel.lock / Cargo.lock in
        // `build_env::compute_env_key`.
        let output = Command::new("bazel")
            .args(self.effective_startup_flags_for(repo_root))
            .args(source_query_args(target, &extra_bazel_flags()))
            .current_dir(repo_root)
            .output()
            .map_err(|source| RepobinError::SpawnBazel {
                action: "query".to_string(),
                source,
            })?;

        if !output.status.success() {
            return Err(RepobinError::BazelQueryFailed {
                target: target.to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }

        let raw = String::from_utf8_lossy(&output.stdout);
        let mut paths = Vec::new();
        for label in raw.lines() {
            let label = label.trim();
            if label.is_empty() {
                continue;
            }
            if let Some(rel_path) = source_label_to_path(label) {
                let abs_path = repo_root.join(&rel_path);
                if abs_path.exists() {
                    paths.push(abs_path);
                }
            }
        }
        Ok(paths)
    }
}

/// Follow symlinks and reject incomplete downloads before caching or dispatching.
pub(crate) fn validate_executable(path: PathBuf, target: &str) -> Result<PathBuf, RepobinError> {
    use std::os::unix::fs::PermissionsExt;

    let validate = || -> io::Result<()> {
        let metadata = std::fs::metadata(&path)?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "not an executable file",
            ));
        }
        Ok(())
    };
    validate().map_err(|source| RepobinError::BuiltExecutableUnavailable {
        target: target.to_string(),
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

/// Argv (after startup flags) for the repobin `bazel build`. Build flags go
/// after `--compilation_mode=opt` so `REPOBIN_BAZEL_BUILD_FLAGS` can override
/// the mode default (CI passes the step's mode so the dispatch build matches
/// the main build), while `--remote_download_outputs=toplevel` goes last so no
/// caller flag or `--config` can revert it to `minimal` and leave the built
/// binary absent on local disk.
fn build_args(target: &str, isolated_output_base: bool, extra_flags: &[String], build_flags: &[String]) -> Vec<String> {
    let mut args: Vec<String> = [
        "build",
        "--color=no",
        "--curses=no",
        "--show_result=0",
        "--noshow_progress",
        "--ui_event_filters=-info",
    ]
    .map(str::to_string)
    .into();
    if isolated_output_base {
        // Never clobber the caller workspace's bazel-bin / bazel-out symlinks
        // when building inside repobin's dedicated output base.
        args.push("--experimental_convenience_symlinks=ignore".to_string());
    }
    // Build repo tools optimized so local runs match release perf.
    args.push("--compilation_mode=opt".to_string());
    args.extend(extra_flags.iter().cloned());
    args.extend(build_flags.iter().cloned());
    // Ensure the top-level binary is materialized on local disk even if a
    // workspace `.bazelrc`, user rc, or `REPOBIN_BAZEL_*` flag sets
    // `--remote_download_minimal` / `--remote_download_outputs=minimal`.
    args.push("--remote_download_outputs=toplevel".to_string());
    args.push(target.to_string());
    args
}

/// Argv (after startup flags) for the executable-path `bazel cquery`; same
/// flag layering as [`build_args`].
fn cquery_args(target: &str, extra_flags: &[String], build_flags: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["cquery", "--color=no", "--curses=no", "--compilation_mode=opt"]
        .map(str::to_string)
        .into();
    args.extend(extra_flags.iter().cloned());
    args.extend(build_flags.iter().cloned());
    args.extend([
        target.to_string(),
        "--output=starlark".to_string(),
        "--starlark:expr=target.files_to_run.executable.path if target.files_to_run.executable else ''".to_string(),
    ]);
    args
}

fn source_query_args(target: &str, extra_flags: &[String]) -> Vec<String> {
    let query = format!("filter('^//', kind('source file', deps({target})) + buildfiles(deps({target})))");
    let mut args = vec![
        "query".to_string(),
        query,
        "--color=no".to_string(),
        "--curses=no".to_string(),
    ];
    args.extend(extra_flags.iter().cloned());
    args
}

pub(crate) fn source_label_to_path(label: &str) -> Option<PathBuf> {
    let rest = label.strip_prefix("//")?;
    let path = match rest.split_once(':') {
        Some(("", file)) => PathBuf::from(file),
        Some((pkg, file)) => PathBuf::from(pkg).join(file),
        None => PathBuf::from(rest),
    };
    Some(path)
}

fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    tx: mpsc::Sender<Vec<u8>>,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                return Ok(());
            }
            if tx.send(buffer[..read].to_vec()).is_err() {
                return Ok(());
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        RealBazel, build_args, cquery_args, resolve_repobin_output_base, source_label_to_path, source_query_args,
        validate_executable,
    };

    #[test]
    fn executable_validation_rejects_missing_dangling_and_non_executable_outputs() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("checkleft");
        let wrapper = temp.path().join("checkleft_opt");
        symlink(&binary, &wrapper).unwrap();
        let target = "//tools/checkleft:checkleft_opt";
        for path in [&binary, &wrapper] {
            let error = validate_executable(path.clone(), target).unwrap_err();
            assert!(error.to_string().contains(target));
            assert!(error.to_string().contains(&path.display().to_string()));
            assert!(
                matches!(error, crate::app::RepobinError::BuiltExecutableUnavailable { source, .. }
                if source.kind() == std::io::ErrorKind::NotFound)
            );
        }

        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(validate_executable(wrapper.clone(), target).is_err());
        assert!(validate_executable(temp.path().to_path_buf(), target).is_err());

        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(validate_executable(binary.clone(), target).unwrap(), binary);
        assert_eq!(validate_executable(wrapper.clone(), target).unwrap(), wrapper);
    }

    #[test]
    fn source_label_to_path_conversions() {
        assert_eq!(
            source_label_to_path("//tools/boss/cli:src/main.rs"),
            Some(PathBuf::from("tools/boss/cli/src/main.rs"))
        );
        assert_eq!(
            source_label_to_path("//tools/boss/engine:src/engine.rs"),
            Some(PathBuf::from("tools/boss/engine/src/engine.rs"))
        );
        assert_eq!(source_label_to_path("//:README.md"), Some(PathBuf::from("README.md")));
        assert_eq!(source_label_to_path("@external//pkg:file.rs"), None);
        assert_eq!(source_label_to_path("not-a-label"), None);
    }

    #[test]
    fn output_base_uses_cache_root_locally_and_defers_to_ci_startup_flags() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo_mono = temp.path().join("mono");
        let repo_other = temp.path().join("other");
        std::fs::create_dir_all(&repo_mono).unwrap();
        std::fs::create_dir_all(&repo_other).unwrap();
        std::fs::write(repo_mono.join("MODULE.bazel"), "module(name = \"mono\")\n").unwrap();
        std::fs::write(repo_other.join("MODULE.bazel"), "module(name = \"hood\")\n").unwrap();

        let cache = Path::new("/cache/repobin");
        assert_eq!(
            resolve_repobin_output_base(Some(cache), &repo_mono, None, false, &[]),
            Some(PathBuf::from("/cache/repobin/bazel-output-base/mono"))
        );
        assert_eq!(
            resolve_repobin_output_base(Some(cache), &repo_other, None, false, &[]),
            Some(PathBuf::from("/cache/repobin/bazel-output-base/hood")),
            "distinct repositories must get isolated dedicated output bases"
        );
        assert_eq!(
            resolve_repobin_output_base(
                Some(cache),
                &repo_mono,
                None,
                false,
                &["--max_idle_secs=300".to_string()]
            ),
            None,
            "CI_BAZEL_STARTUP_FLAGS must keep CI's single managed server unless overridden"
        );
        assert_eq!(
            resolve_repobin_output_base(
                Some(cache),
                &repo_mono,
                Some(Path::new("/custom/ob")),
                false,
                &["--max_idle_secs=300".to_string()]
            ),
            Some(PathBuf::from("/custom/ob"))
        );
        assert_eq!(
            resolve_repobin_output_base(Some(cache), &repo_mono, None, true, &[]),
            None
        );
        assert_eq!(resolve_repobin_output_base(None, &repo_mono, None, false, &[]), None);
    }

    #[test]
    fn real_bazel_startup_flags_include_dedicated_output_base_when_configured() {
        let bazel = RealBazel::with_output_base(false, Some(PathBuf::from("/tmp/repobin-ob")));
        let flags = bazel.effective_startup_flags_for(Path::new("/repo"));
        assert!(flags.contains(&"--output_base=/tmp/repobin-ob".to_string()));
        assert!(flags.contains(&"--max_idle_secs=1800".to_string()));
    }

    #[test]
    fn build_flags_reach_build_and_cquery_but_not_query() {
        let extra = ["--config=ci-linux".to_string()];
        let build_flags = ["--compilation_mode=fastbuild", "--config=ci-strip"].map(str::to_string);
        let target = "//tools/repobin:repobin";

        let build = build_args(target, false, &extra, &build_flags);
        let cquery = cquery_args(target, &extra, &build_flags);
        let query = source_query_args(target, &extra);

        for (name, argv) in [("build", &build), ("cquery", &cquery)] {
            for flag in &build_flags {
                assert!(argv.contains(flag), "{name} argv missing {flag}: {argv:?}");
            }
            assert!(argv.contains(&"--config=ci-linux".to_string()), "{name}: {argv:?}");
            // Step flags come after the opt default so they override it.
            let opt = argv.iter().position(|a| a == "--compilation_mode=opt").unwrap();
            let fast = argv.iter().position(|a| a == "--compilation_mode=fastbuild").unwrap();
            assert!(opt < fast, "{name}: {argv:?}");
        }
        assert_eq!(build.last().map(String::as_str), Some(target));
        assert!(
            !query
                .iter()
                .any(|a| a.contains("compilation_mode") || a.contains("ci-strip")),
            "{query:?}"
        );
        assert!(query.contains(&"--config=ci-linux".to_string()));
    }

    #[test]
    fn toplevel_download_flag_overrides_minimal_in_caller_flags() {
        let extra = ["--remote_download_minimal".to_string()];
        let build_flags = ["--remote_download_outputs=minimal".to_string()];
        let argv = build_args("//tools/checkleft:checkleft_opt", true, &extra, &build_flags);
        let minimal_pos = argv
            .iter()
            .rposition(|a| a == "--remote_download_minimal" || a == "--remote_download_outputs=minimal")
            .unwrap();
        let toplevel_pos = argv
            .iter()
            .rposition(|a| a == "--remote_download_outputs=toplevel")
            .unwrap();
        assert!(
            minimal_pos < toplevel_pos,
            "--remote_download_outputs=toplevel must come after caller minimal flags: {argv:?}"
        );
    }

    #[test]
    fn query_argv_carries_only_query_safe_repobin_bazel_flags() {
        // CI puts the OS config, GC cap and remote flags in REPOBIN_BAZEL_FLAGS
        // (passed to query); the step's --compilation_mode / --config=ci-strip /
        // --define live in REPOBIN_BAZEL_BUILD_FLAGS, which query never sees.
        let extra = ["--config=ci-linux", "--experimental_disk_cache_gc_max_size=20G"].map(str::to_string);
        assert_eq!(
            source_query_args("//tools/repobin:repobin", &extra),
            [
                "query",
                "filter('^//', kind('source file', deps(//tools/repobin:repobin)) + buildfiles(deps(//tools/repobin:repobin)))",
                "--color=no",
                "--curses=no",
                "--config=ci-linux",
                "--experimental_disk_cache_gc_max_size=20G",
            ]
        );
    }
}
