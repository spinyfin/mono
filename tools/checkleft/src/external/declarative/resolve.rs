//! Framework-owned binary resolution.
//!
//! A declared binary requirement is resolved to a concrete command by the
//! *framework*, not by any guest code. Three resolvers are supported:
//!
//! - [`BinaryBinding::Path`] — a direct path or PATH name, located once before the
//!   child environment is cleared. Valid as a default binding or a CHECKS-config
//!   override; never accepted as a fallback.
//! - [`BinaryBinding::Bazel`] — a Bazel label, built then resolved to its
//!   executable. **Environment-conditional**: it requires a Bazel workspace, so it
//!   works in-repo but not in standalone checkleft. It reuses the *same* resolver
//!   the built-in buildifier check uses ([`resolve_bazel_target_executable`]),
//!   which proves the framework can own what the built-in hand-rolled.
//! - [`BinaryBinding::Npm`] — a version-pinned npm package, resolved to
//!   `npx --yes <package>@<version>` using the SHA-verified Node runtime in
//!   checkleft’s cache. The version pin precedes the check’s own args as a
//!   [`ResolvedBinary::prefix_args`] entry, so npx runs exactly the pinned release.
//!
//! A CHECKS-config override may substitute a different binding per declared name,
//! keeping CHECKS.yaml thin (enable + repo-specific overrides only) while the
//! definition lives in the package manifest. An `npm` override may set only the
//! field it wants to change (e.g. just `version`); omitted fields inherit from the
//! default `npm` binding.
//!
//! Resolution fails closed instead of falling back to a host PATH binary.
//! Alternate Bazel/npm bindings may still declare a pinned fallback.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use super::{BinaryBinding, BinaryRequirement};
use crate::external::timeout::{CheckDeadline, SubprocessTimeout, output_with_timeout};

/// A declared binary resolved to a concrete command: the program to spawn plus any
/// prefix args that must precede the invocation's own templated args.
///
/// `path`/`bazel` bindings resolve to a bare program (`prefix_args` empty). The
/// `npm` binding resolves to `npx` with `["--yes", "<package>@<version>"]` as
/// prefix args, so the version pin precedes the check's own arguments.
///
/// `display_invocation` is the human-readable form used in remediation templates
/// via `{{needs.<name>.invocation}}`. It must be runnable on any host, so npm
/// bindings render a host-independent `npx --yes '<package>@<version>'` rather
/// than machine-local cache paths; path/bazel bindings use the program string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub program: PathBuf,
    pub prefix_args: Vec<String>,
    pub display_invocation: String,
}

impl ResolvedBinary {
    /// A bare program with no prefix args (the common `path`/`bazel` case).
    fn bare(program: PathBuf) -> Self {
        let display_invocation = program.to_string_lossy().into_owned();
        Self {
            program,
            prefix_args: Vec::new(),
            display_invocation,
        }
    }
}

/// Resolve every declared binary to a concrete command, honoring CHECKS-config
/// overrides. Returns a map keyed by the declared name.
pub fn resolve_all(
    repo_root: &Path,
    needs: &BTreeMap<String, BinaryRequirement>,
    config: &toml::Value,
    check_id: &str,
    timeout_ms: u64,
) -> Result<BTreeMap<String, ResolvedBinary>> {
    resolve_all_with_deadline(repo_root, needs, config, check_id, CheckDeadline::new(timeout_ms))
}

enum NpmRuntime {
    Provision,
    #[cfg(test)]
    Injected(Option<PathBuf>),
}

/// Resolve every declared binary under a check-wide execution deadline.
pub(crate) fn resolve_all_with_deadline(
    repo_root: &Path,
    needs: &BTreeMap<String, BinaryRequirement>,
    config: &toml::Value,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<BTreeMap<String, ResolvedBinary>> {
    resolve_all_with_runtime(repo_root, needs, config, &NpmRuntime::Provision, check_id, deadline)
}

/// Inner resolver with the located `npx` (or `None`) injected. Split out so tests
/// can drive both the resolved-pin and missing-runtime error paths deterministically
/// without depending on the host PATH.
#[cfg(test)]
pub(crate) fn resolve_all_with_npx(
    repo_root: &Path,
    needs: &BTreeMap<String, BinaryRequirement>,
    config: &toml::Value,
    npx: Option<&Path>,
) -> Result<BTreeMap<String, ResolvedBinary>> {
    resolve_all_with_runtime(
        repo_root,
        needs,
        config,
        &NpmRuntime::Injected(npx.map(Path::to_owned)),
        "binary resolution",
        CheckDeadline::new(crate::external::timeout::resolve_timeout_ms(
            None,
            0,
            crate::external::timeout::DECLARATIVE_HOST_CEILING_TIMEOUT_MS,
        )),
    )
}

fn resolve_all_with_runtime(
    repo_root: &Path,
    needs: &BTreeMap<String, BinaryRequirement>,
    config: &toml::Value,
    npx: &NpmRuntime,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<BTreeMap<String, ResolvedBinary>> {
    let mut resolved = BTreeMap::new();
    for (name, requirement) in needs {
        let override_binding = override_binding(name, requirement, config)
            .transpose()
            .with_context(|| format!("invalid config override for binary `{name}`"))?;

        let binary = if let Some(binding) = override_binding {
            resolve_binding(repo_root, &binding, npx, check_id, deadline)
                .with_context(|| format!("failed to resolve declared binary `{name}`"))?
        } else {
            resolve_requirement(repo_root, name, requirement, npx, check_id, deadline)?
        };

        resolved.insert(name.clone(), binary);
    }
    Ok(resolved)
}

/// Resolve using the default binding, falling back if declared and the primary
/// (bazel/npm) binding fails to resolve. A `path` default always resolves, so it
/// never reaches the fallback branch.
fn resolve_requirement(
    repo_root: &Path,
    name: &str,
    requirement: &BinaryRequirement,
    npx: &NpmRuntime,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<ResolvedBinary> {
    match resolve_binding(repo_root, &requirement.default, npx, check_id, deadline) {
        Ok(binary) => Ok(binary),
        Err(err) => {
            let Some(fallback) = &requirement.fallback else {
                return Err(err).with_context(|| {
                    format!("failed to resolve declared binary `{name}`; provision its declared toolchain")
                });
            };
            if matches!(fallback, BinaryBinding::Path(_)) {
                return Err(err).with_context(|| {
                    format!(
                        "failed to resolve `{name}`; host PATH fallbacks are disabled; provision the declared toolchain"
                    )
                });
            }
            let fallback_binary = resolve_binding(repo_root, fallback, npx, check_id, deadline).with_context(|| {
                format!("primary resolution of `{name}` failed AND fallback resolution also failed")
            })?;
            let version = match binary_version_string_with_timeout(
                &fallback_binary.program,
                check_id,
                &format!(
                    "version probe for fallback binary `{}`",
                    fallback_binary.program.display()
                ),
                deadline.remaining_ms(),
            ) {
                Ok(version) => version,
                Err(err) if err.downcast_ref::<SubprocessTimeout>().is_some() => return Err(err),
                Err(_) => String::new(),
            };
            eprintln!(
                "warning: checkleft: `{name}`: hermetic toolchain unresolved ({err:#}); \
                 using alternate pinned binary `{}` ({})",
                fallback_binary.program.display(),
                if version.is_empty() {
                    "version unknown".to_owned()
                } else {
                    version
                }
            );
            Ok(fallback_binary)
        }
    }
}

fn resolve_binding(
    repo_root: &Path,
    binding: &BinaryBinding,
    npx: &NpmRuntime,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<ResolvedBinary> {
    match binding {
        BinaryBinding::Path(path) => Ok(ResolvedBinary::bare(resolve_path_binding(repo_root, path))),
        BinaryBinding::Bazel(target) => Ok(ResolvedBinary::bare(resolve_bazel_target_executable(
            repo_root, target, check_id, deadline,
        )?)),
        BinaryBinding::Npm { package, version } => resolve_npm_binding(package, version, npx, check_id, deadline),
    }
}

/// Resolve a package using the provisioned pinned Node distribution.
fn resolve_npm_binding(
    package: &str,
    version: &str,
    npx: &NpmRuntime,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<ResolvedBinary> {
    let npx = match npx {
        NpmRuntime::Provision => super::node::provision(check_id, deadline)?,
        #[cfg(test)]
        NpmRuntime::Injected(npx) => npx.clone().ok_or_else(|| {
            anyhow::anyhow!("pinned npx unavailable; cannot provision npm package `{package}@{version}`")
        })?,
    };
    // Remediation text is read on other machines (e.g. from CI logs), so it must
    // not embed this host's cache paths; `checkleft fix` provisions the pinned Node.
    let display_invocation = format!(
        "npx --yes {}",
        crate::install::shell_single_quote(&format!("{package}@{version}")),
    );
    Ok(ResolvedBinary {
        program: npx,
        // `--yes` auto-confirms fetching the pinned package non-interactively (CI);
        // the `<package>@<version>` spec forces the exact release.
        prefix_args: vec!["--yes".to_owned(), format!("{package}@{version}")],
        display_invocation,
    })
}

/// Resolve a `path` binding to a concrete program path.
///
/// - A **bare name** (no path separator) is located once before the child
///   environment is cleared; the resolved tool directory becomes part of PATH.
/// - An **absolute path** is used as-is.
/// - A **relative path with a separator** (e.g. a `bazel-bin/…/launcher` produced
///   by the `local_check` bazel rule, which is how the folded `exec` tier ships a
///   binary) is joined to `repo_root`. `Command` program resolution combined with
///   `current_dir` is platform-specific for relative program paths, so we anchor
///   it to the repo root to make the spawn unambiguous — matching the old exec
///   runtime, which resolved repo-relative executables against the root.
fn resolve_path_binding(repo_root: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    let has_separator = path.contains('/') || path.contains('\\');
    if candidate.is_absolute() || !has_separator {
        crate::external::environment::locate(candidate)
    } else {
        repo_root.join(candidate)
    }
}

/// Returns the trimmed first line of `binary --version`, or an empty string
/// when the probe cannot run or emits non-UTF-8 output.
///
/// This preserves the original best-effort public API. Runtime resolution uses
/// [`binary_version_string_with_timeout`] so it can distinguish timeouts.
pub fn binary_version_string(binary: &Path) -> String {
    binary_version_string_with_timeout(
        binary,
        "binary version probe",
        &format!("version probe for binary `{}`", binary.display()),
        crate::external::timeout::resolve_timeout_ms(
            None,
            0,
            crate::external::timeout::DECLARATIVE_HOST_CEILING_TIMEOUT_MS,
        ),
    )
    .unwrap_or_default()
}

/// Returns the trimmed first line of `binary --version` under the supplied
/// timeout, preserving errors for callers that must fail closed on deadlines.
fn binary_version_string_with_timeout(
    binary: &Path,
    check_id: &str,
    subprocess: &str,
    timeout_ms: u64,
) -> Result<String> {
    let mut command = Command::new(binary);
    command.arg("--version");
    let output = output_with_timeout(&mut command, check_id, subprocess, timeout_ms)?;
    Ok(String::from_utf8(output.stdout)
        .ok()
        .and_then(|version| version.lines().next().map(|line| line.trim().to_owned()))
        .unwrap_or_default())
}

/// Read an optional `applies_to` glob list override from the per-check `config` blob.
///
/// When `applies_to` is present in `config`, its value REPLACES the definition's
/// `applies_to` list entirely. The override uses the same glob vocabulary as the
/// check definition — a list of one or more glob strings. An empty list is rejected:
/// to disable a check entirely, use `enabled: false` instead.
///
/// Returns `None` when no override is present (caller uses the definition's list).
/// Returns `Some(Err(...))` on a malformed override.
/// Returns `Some(Ok(globs))` with the replacement list when the override is valid.
pub fn override_applies_to(config: &toml::Value) -> Option<Result<Vec<String>>> {
    let value = config.get("applies_to")?;
    let array = match value.as_array() {
        Some(arr) => arr,
        None => {
            return Some(Err(anyhow::anyhow!(
                "`applies_to` config override must be a list of glob strings, not a scalar"
            )));
        }
    };
    if array.is_empty() {
        return Some(Err(anyhow::anyhow!(
            "`applies_to` config override must not be empty; \
              use `enabled: false` to disable the check instead"
        )));
    }
    let mut globs = Vec::with_capacity(array.len());
    for (i, entry) in array.iter().enumerate() {
        match entry.as_str() {
            Some(s) if !s.trim().is_empty() => {
                if let Some(reason) = crate::glob_scope::structurally_empty_reason(s, false) {
                    return Some(Err(anyhow::anyhow!(
                        "`applies_to[{i}]` config override pattern `{s}` can never match any \
                         changeset path: {reason}"
                    )));
                }
                globs.push(s.to_owned())
            }
            Some(_) => {
                return Some(Err(anyhow::anyhow!(
                    "`applies_to[{i}]` config override entry must not be empty"
                )));
            }
            None => {
                return Some(Err(anyhow::anyhow!(
                    "`applies_to[{i}]` config override entry must be a string"
                )));
            }
        }
    }
    Some(Ok(globs))
}

/// Read an optional binding override from `config` at `needs.<name>.{path|bazel|npm}`.
///
/// An `npm` override may set only the field it wants to change; any omitted
/// `package`/`version` is inherited from the requirement's default `npm` binding,
/// so a repo can re-pin the version with just `needs.<name>.npm.version = "<X>"`.
fn override_binding(
    name: &str,
    requirement: &BinaryRequirement,
    config: &toml::Value,
) -> Option<Result<BinaryBinding>> {
    let entry = config.get("needs")?.get(name)?;
    let bazel = entry.get("bazel").and_then(toml::Value::as_str);
    let path = entry.get("path").and_then(toml::Value::as_str);
    let npm = entry.get("npm");

    let set_count = bazel.is_some() as u8 + path.is_some() as u8 + npm.is_some() as u8;
    if set_count == 0 {
        return Some(Err(anyhow::anyhow!(
            "override for `{name}` must set `bazel`, `path`, or `npm`"
        )));
    }
    if set_count > 1 {
        return Some(Err(anyhow::anyhow!(
            "override for `{name}` sets more than one of `bazel`/`path`/`npm`; set exactly one"
        )));
    }

    let result = if let Some(bazel) = bazel {
        Ok(BinaryBinding::Bazel(bazel.to_owned()))
    } else if let Some(path) = path {
        Ok(BinaryBinding::Path(path.to_owned()))
    } else {
        override_npm_binding(name, requirement, npm.expect("npm set when others unset"))
    };

    Some(result.and_then(|binding| match &binding {
        BinaryBinding::Path(value) | BinaryBinding::Bazel(value) if value.trim().is_empty() => {
            bail!("override for `{name}` must not be empty")
        }
        BinaryBinding::Npm { package, version } if package.trim().is_empty() || version.trim().is_empty() => {
            bail!("`npm` override for `{name}` must not have an empty `package` or `version`")
        }
        _ => Ok(binding),
    }))
}

/// Build an `npm` override binding, inheriting `package`/`version` from the
/// requirement's default `npm` binding for any field the override omits.
fn override_npm_binding(name: &str, requirement: &BinaryRequirement, npm: &toml::Value) -> Result<BinaryBinding> {
    let (default_package, default_version) = match &requirement.default {
        BinaryBinding::Npm { package, version } => (Some(package.as_str()), Some(version.as_str())),
        _ => (None, None),
    };
    let package = npm.get("package").and_then(toml::Value::as_str).or(default_package);
    let version = npm.get("version").and_then(toml::Value::as_str).or(default_version);
    match (package, version) {
        (Some(package), Some(version)) => Ok(BinaryBinding::Npm {
            package: package.to_owned(),
            version: version.to_owned(),
        }),
        _ => bail!(
            "`npm` override for `{name}` must set `package` and `version` \
             (or omit them to inherit from a default `npm` binding)"
        ),
    }
}

/// Construct provisioning commands with canonical startup flags and environment.
#[cfg(test)]
pub(super) fn bazel_resolve_command(repo_root: &Path, launcher: &Path, target: &str, build: bool) -> Command {
    bazel_resolve_command_with_ci_flags(repo_root, launcher, target, build, &super::ci_bazel_flags())
}

/// Startup flags for a tool-resolution Bazel command. External-repository
/// labels use repobin's dedicated tool output base so they do not share the
/// workspace server. Main-repository labels and CI keep the step's daemon.
fn tool_resolution_startup_flags(repo_root: &Path, target: &str) -> Vec<String> {
    #[cfg(checkleft_with_repobin_cache)]
    {
        if is_external_repository_label(target) {
            return repobin::tool_cache::resolution_startup_flags(repo_root);
        }
    }
    let _ = (repo_root, target);
    super::ci_bazel_startup_flags()
}

/// Build a resolution command, with the CI per-command flags passed in so they can be pinned in tests.
#[cfg(test)]
pub(super) fn bazel_resolve_command_with_ci_flags(
    repo_root: &Path,
    launcher: &Path,
    target: &str,
    build: bool,
    ci_flags: &[String],
) -> Command {
    bazel_resolve_command_with_flags(
        repo_root,
        launcher,
        target,
        build,
        ci_flags,
        &tool_resolution_startup_flags(repo_root, target),
    )
}

fn bazel_resolve_command_with_flags(
    repo_root: &Path,
    launcher: &Path,
    target: &str,
    build: bool,
    ci_flags: &[String],
    startup_flags: &[String],
) -> Command {
    let mut command = Command::new(crate::external::environment::locate(launcher));
    command
        .args(startup_flags)
        .arg(if build { "build" } else { "cquery" })
        .args(ci_flags)
        .args(["--color=no", "--curses=no", "--noshow_progress"]);
    if startup_flags.iter().any(|flag| flag.starts_with("--output_base=")) {
        command.arg("--experimental_convenience_symlinks=ignore");
    }
    if build {
        command
            .args([
                "--show_result=0",
                "--ui_event_filters=-info",
                // Tool lookup runs the binary from disk (rustfmt, buildifier,
                // cache_registry_check). The workspace default is
                // --remote_download_outputs=minimal.
                "--remote_download_outputs=toplevel",
            ])
            .arg(target);
    } else {
        command
            .arg(target)
            .arg("--output=starlark")
            .arg("--starlark:expr=target.files_to_run.executable.path if target.files_to_run.executable else ''");
    }
    command.current_dir(repo_root);
    command
}

/// Workspace files hashed into the in-process key when the on-disk tool cache
/// is not compiled in (crates.io builds). The in-repo binary keys on the
/// per-module lockfile pin instead (see [`tool_cache_key`]).
const BAZEL_RESOLUTION_INPUTS: &[&str] = &[
    "MODULE.bazel",
    "MODULE.bazel.lock",
    "WORKSPACE",
    "WORKSPACE.bazel",
    "WORKSPACE.bzlmod",
    ".bazelversion",
    ".bazeliskrc",
    ".bazelrc",
];

/// One resolved-executable slot. Its mutex is held while the first caller
/// builds, so callers that arrive meanwhile wait for that build instead of
/// queueing their own.
type ResolvedTool = Arc<Mutex<Option<PathBuf>>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ResolvedToolKey {
    repo_root: PathBuf,
    target: String,
    /// Digest of [`BAZEL_RESOLUTION_INPUTS`] when the lookup was made.
    inputs_sha256: String,
}

fn resolved_tools() -> &'static Mutex<HashMap<ResolvedToolKey, ResolvedTool>> {
    static RESOLVED: OnceLock<Mutex<HashMap<ResolvedToolKey, ResolvedTool>>> = OnceLock::new();
    RESOLVED.get_or_init(Default::default)
}

/// Digest of the contents of [`BAZEL_RESOLUTION_INPUTS`] under `repo_root`. A
/// missing file contributes its absence, so adding or removing one changes the
/// digest just as editing one does.
fn bazel_resolution_inputs_sha256(repo_root: &Path) -> String {
    let mut hasher = Sha256::new();
    for name in BAZEL_RESOLUTION_INPUTS {
        hasher.update(name.as_bytes());
        match std::fs::read(repo_root.join(name)) {
            Ok(contents) => {
                hasher.update([1u8]);
                hasher.update((contents.len() as u64).to_le_bytes());
                hasher.update(&contents);
            }
            Err(_) => hasher.update([0u8]),
        }
    }
    format!("{:x}", hasher.finalize())
}

/// Resolve a Bazel label to its built executable. A label in an external
/// repository is built at most once per process for a given state of the
/// workspace's Bazel inputs, and the result is staged in the same content-keyed
/// cache `repobin exec` uses so a later process can serve it without asking
/// the workspace Bazel server.
///
/// Several checks declare the same tool (`format/bazel` and `lint/bazel` both
/// run buildifier) and run concurrently. Each cold resolution is a `bazel build`
/// and a `bazel cquery`, and every Bazel command queues for the workspace's
/// single server, so the first caller for a label does that work and callers
/// that arrive while it runs wait for it and reuse the path. A warm hit for
/// rustfmt or buildifier does not take the server at all.
///
/// The on-disk entry is keyed on the label, the host toolchain, `MODULE.bazel`,
/// and the lockfile lines that mention that external module — not the whole
/// `MODULE.bazel.lock`. A lockfile-only rebase that does not change the
/// module still hits. A miss builds in a dedicated output base so it does
/// not wait on the workspace Bazel server. A label in the main repository is
/// never remembered: its BUILD files, sources and loaded `.bzl` files are
/// inputs that no fixed file list covers, and a `checkleft fix` pass may
/// rewrite them. A failed resolution is not remembered: the next caller
/// tries again and reports its own error.
pub(crate) fn resolve_bazel_target_executable(
    repo_root: &Path,
    target: &str,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<PathBuf> {
    resolve_bazel_target_executable_with_tracker(repo_root, target, None, resolutions_in_flight(), deadline, || {
        build_and_locate_bazel_target(repo_root, Path::new("bazel"), target, check_id, deadline)
    })
}

/// How many Bazel tool resolutions are in progress, counting the ones still
/// waiting for another check's build of the same label.
struct ResolutionsInFlight {
    count: Mutex<usize>,
    idle: std::sync::Condvar,
    #[cfg(test)]
    enters: std::sync::atomic::AtomicUsize,
}

impl ResolutionsInFlight {
    const fn new() -> Self {
        Self {
            count: Mutex::new(0),
            idle: std::sync::Condvar::new(),
            #[cfg(test)]
            enters: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn wait_idle(&self, max_wait: std::time::Duration) -> bool {
        let count = self.count.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (count, _timed_out) = self
            .idle
            .wait_timeout_while(count, max_wait, |count| *count > 0)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *count == 0
    }
}

fn resolutions_in_flight() -> &'static ResolutionsInFlight {
    static IN_FLIGHT: ResolutionsInFlight = ResolutionsInFlight::new();
    &IN_FLIGHT
}

/// Marks one resolution as in progress until dropped.
struct ResolutionInFlight<'a> {
    tracker: &'a ResolutionsInFlight,
}

impl<'a> ResolutionInFlight<'a> {
    fn enter(tracker: &'a ResolutionsInFlight) -> Self {
        #[cfg(test)]
        tracker.enters.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *tracker.count.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        Self { tracker }
    }
}

impl Drop for ResolutionInFlight<'_> {
    fn drop(&mut self) {
        let mut count = self
            .tracker
            .count
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.tracker.idle.notify_all();
        }
    }
}

/// Wait until no check in this process is resolving a Bazel tool, for at most
/// `max_wait`. Returns whether that state was reached.
///
/// A Bazel server runs one command at a time. Resolving a tool takes two short
/// commands; an aspect build can take minutes. A check about to start the long
/// one calls this first, so the checks that only need a formatter are not left
/// queued behind it for the whole build (and past their own time limits when
/// the build is slow). Checks start together and reach their resolution within
/// moments, well before a caller here has finished its own target query, so
/// this orders the commands the way a person would: short ones first.
pub(super) fn wait_for_bazel_tool_resolutions(max_wait: std::time::Duration) -> bool {
    resolutions_in_flight().wait_idle(max_wait)
}

/// Whether `target` names a target in an external repository (`@repo//...`),
/// as opposed to the main repository (`//...`, `:name`, `@//...`, `@@//...`).
fn is_external_repository_label(target: &str) -> bool {
    let repo = target.trim_start_matches('@');
    target.starts_with('@') && !repo.starts_with("//") && !repo.is_empty()
}

/// [`resolve_bazel_target_executable`] with the build step supplied, so the
/// sharing can be tested without a Bazel workspace. `cache_root` overrides
/// the shared on-disk tool cache (`None` uses the process default).
#[cfg(test)]
fn resolve_bazel_target_executable_with(
    repo_root: &Path,
    target: &str,
    cache_root: Option<&Path>,
    build: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    resolve_bazel_target_executable_with_tracker(
        repo_root,
        target,
        cache_root,
        resolutions_in_flight(),
        CheckDeadline::new(900_000),
        build,
    )
}

fn resolve_bazel_target_executable_with_tracker(
    repo_root: &Path,
    target: &str,
    cache_root: Option<&Path>,
    in_flight: &ResolutionsInFlight,
    deadline: CheckDeadline,
    build: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    if !is_external_repository_label(target) {
        let _in_flight = ResolutionInFlight::enter(in_flight);
        return build();
    }

    if let Some(executable) = tool_cache_lookup(cache_root, repo_root, target) {
        let _span = crate::timings::span(|| format!("serve `{target}` from the content-keyed tool cache"));
        return Ok(executable);
    }

    let _in_flight = ResolutionInFlight::enter(in_flight);
    let _ = deadline;
    #[cfg(checkleft_with_repobin_cache)]
    let _output_base = {
        let _waiting = crate::timings::span(|| format!("wait for output base while resolving `{target}`"));
        repobin::tool_cache::hold_resolution_output_base(
            repo_root,
            target,
            std::time::Duration::from_millis(deadline.remaining_ms()),
        )?
    };
    if let Some(executable) = tool_cache_lookup(cache_root, repo_root, target) {
        return Ok(executable);
    }
    let key = ResolvedToolKey {
        repo_root: repo_root.to_owned(),
        target: target.to_owned(),
        inputs_sha256: tool_cache_key(repo_root, target),
    };
    let slot = Arc::clone(
        resolved_tools()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(key)
            .or_default(),
    );

    let waiting = crate::timings::span(|| format!("wait for `{target}`, which another check is resolving"));
    let mut resolved = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(executable) = resolved.as_ref() {
        return Ok(executable.clone());
    }
    waiting.cancel();

    let executable = build()?;
    let executable = tool_cache_record(cache_root, repo_root, target, &executable).unwrap_or(executable);
    *resolved = Some(executable.clone());
    Ok(executable)
}

/// On-disk lookup of an already-built external-repository tool. A hit does not
/// take the workspace Bazel server. Compiled into the in-repo binary; crates.io
/// builds keep asking Bazel.
fn tool_cache_lookup(cache_root: Option<&Path>, repo_root: &Path, target: &str) -> Option<PathBuf> {
    #[cfg(checkleft_with_repobin_cache)]
    {
        let root = cache_root
            .map(Path::to_path_buf)
            .or_else(repobin::tool_cache::cache_root)?;
        repobin::tool_cache::lookup(
            &root,
            repo_root,
            target,
            &super::ci_bazel_flags(),
            &super::ci_bazel_startup_flags(),
        )
    }
    #[cfg(not(checkleft_with_repobin_cache))]
    {
        let _ = (cache_root, repo_root, target);
        None
    }
}

fn tool_cache_record(cache_root: Option<&Path>, repo_root: &Path, target: &str, executable: &Path) -> Option<PathBuf> {
    #[cfg(checkleft_with_repobin_cache)]
    {
        let root = cache_root
            .map(Path::to_path_buf)
            .or_else(repobin::tool_cache::cache_root)?;
        repobin::tool_cache::record(
            &root,
            repo_root,
            target,
            &super::ci_bazel_flags(),
            &super::ci_bazel_startup_flags(),
            executable,
        )
    }
    #[cfg(not(checkleft_with_repobin_cache))]
    {
        let _ = (cache_root, repo_root, target, executable);
        None
    }
}

fn tool_cache_key(repo_root: &Path, target: &str) -> String {
    #[cfg(checkleft_with_repobin_cache)]
    {
        if let Some(key) = repobin::tool_cache::env_key(
            repo_root,
            target,
            &super::ci_bazel_flags(),
            &super::ci_bazel_startup_flags(),
        ) {
            return key;
        }
    }
    #[cfg(not(checkleft_with_repobin_cache))]
    let _ = target;
    bazel_resolution_inputs_sha256(repo_root)
}

/// Builds `target` and resolves its executable path via `bazel cquery --output=starlark`.
/// Returns an absolute path to the built binary.
fn build_and_locate_bazel_target(
    repo_root: &Path,
    launcher: &Path,
    target: &str,
    check_id: &str,
    deadline: CheckDeadline,
) -> Result<PathBuf> {
    build_and_locate_bazel_target_with_flags(
        repo_root,
        launcher,
        target,
        check_id,
        deadline,
        &tool_resolution_startup_flags(repo_root, target),
    )
}

fn build_and_locate_bazel_target_with_flags(
    repo_root: &Path,
    launcher: &Path,
    target: &str,
    check_id: &str,
    deadline: CheckDeadline,
    startup_flags: &[String],
) -> Result<PathBuf> {
    let mut build = bazel_resolve_command_with_flags(
        repo_root,
        launcher,
        target,
        true,
        &super::ci_bazel_flags(),
        startup_flags,
    );
    let build_output = output_with_timeout(
        &mut build,
        check_id,
        &format!("Bazel build while resolving `{target}`"),
        deadline.remaining_ms(),
    )?;

    if !build_output.status.success() {
        let stderr = String::from_utf8_lossy(&build_output.stderr);
        bail!(
            "`bazel build {target}` failed (exit {}): {}",
            build_output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }

    let mut cquery = bazel_resolve_command_with_flags(
        repo_root,
        launcher,
        target,
        false,
        &super::ci_bazel_flags(),
        startup_flags,
    );
    let cquery_output = output_with_timeout(
        &mut cquery,
        check_id,
        &format!("Bazel cquery while resolving `{target}`"),
        deadline.remaining_ms(),
    )?;

    if !cquery_output.status.success() {
        let stderr = String::from_utf8_lossy(&cquery_output.stderr);
        bail!(
            "`bazel cquery {target}` failed (exit {}): {}",
            cquery_output.status.code().unwrap_or(-1),
            stderr.trim()
        );
    }

    let raw = String::from_utf8_lossy(&cquery_output.stdout)
        .trim()
        .trim_matches('"')
        .to_string();

    if raw.is_empty() {
        bail!(
            "bazel target `{target}` does not produce an executable \
             (cquery returned an empty path)"
        );
    }

    let path = PathBuf::from(raw);
    if path.is_absolute() {
        Ok(path)
    } else if let Some(output_base) = startup_flags
        .iter()
        .find_map(|flag| flag.strip_prefix("--output_base=").map(PathBuf::from))
    {
        let candidate = output_base.join("execroot/_main").join(&path);
        if candidate.is_file() {
            return Ok(candidate);
        }
        let mut info = Command::new(crate::external::environment::locate(launcher));
        info.args(startup_flags)
            .args(["info", "execution_root"])
            .current_dir(repo_root);
        let output = output_with_timeout(&mut info, check_id, "Bazel execution root", deadline.remaining_ms())?;
        if !output.status.success() {
            bail!(
                "bazel info execution_root failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let root = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        if !root.is_absolute() {
            bail!("bazel info execution_root did not return an absolute path");
        }
        Ok(root.join(path))
    } else {
        Ok(repo_root.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for `bazel` that appends its subcommand to `log` and, for
    /// `cquery`, prints the path of a "built" executable. Lets the real
    /// build-then-locate sequence run without a Bazel workspace.
    #[cfg(unix)]
    fn fake_bazel(dir: &Path, log: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let launcher = dir.join("bazel");
        std::fs::write(
            &launcher,
            format!(
                "#!/bin/sh\nroot='{dir}'\nfor arg in \"$@\"; do case \"$arg\" in --output_base=*) root=\"${{arg#--output_base=}}/execroot/_main\";; esac; done\nfor arg in \"$@\"; do case \"$arg\" in build|cquery) echo \"$arg\" >> '{log}'; \
                 mkdir -p \"$root/bazel-out/bin\"; printf '%s\\n' '#!/bin/sh' > \"$root/bazel-out/bin/tool\"; \
                 chmod 755 \"$root/bazel-out/bin/tool\"; \
                 [ \"$arg\" = cquery ] && echo 'bazel-out/bin/tool'; exit 0;; esac; done\n",
                log = log.display(),
                dir = dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        launcher
    }

    #[cfg(unix)]
    #[test]
    fn dedicated_base_preserves_workspace_outputs_and_locates_its_own_executable() {
        let repo = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), repo.path().join("bazel-out")).unwrap();
        let base = repo.path().join("tool-base");
        let flags = vec![format!("--output_base={}", base.display())];
        let launcher = fake_bazel(repo.path(), &repo.path().join("log"));
        for build in [true, false] {
            let command = bazel_resolve_command_with_flags(repo.path(), &launcher, "@tools//:fmt", build, &[], &flags);
            assert!(
                command
                    .get_args()
                    .any(|arg| arg == "--experimental_convenience_symlinks=ignore")
            );
        }
        let executable = build_and_locate_bazel_target_with_flags(
            repo.path(),
            &launcher,
            "@tools//:fmt",
            "format/test",
            CheckDeadline::new(60_000),
            &flags,
        )
        .unwrap();
        assert_eq!(executable, base.join("execroot/_main/bazel-out/bin/tool"));
        assert!(executable.is_file());
        assert_eq!(std::fs::read_link(repo.path().join("bazel-out")).unwrap(), other.path());
        assert!(!other.path().join("bin/tool").exists());
    }

    #[cfg(unix)]
    #[test]
    fn checks_that_share_a_bazel_tool_build_it_once() {
        let repo = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".bazelversion"), "9.3.3\n").unwrap();
        std::fs::write(repo.path().join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        std::fs::write(
            repo.path().join("MODULE.bazel.lock"),
            "{\"modules/tools/1\": \"initial\", \"other\": 0}\n",
        )
        .unwrap();
        let log = repo.path().join("bazel.log");
        let launcher = fake_bazel(repo.path(), &log);
        let resolve = |target: &str| {
            resolve_bazel_target_executable_with(repo.path(), target, Some(cache.path()), || {
                build_and_locate_bazel_target(
                    repo.path(),
                    &launcher,
                    target,
                    "format/bazel",
                    CheckDeadline::new(60_000),
                )
            })
        };

        // Eight concurrent requests for one label, as concurrent checks make them.
        let resolved: Vec<PathBuf> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| resolve("@tools//:fmt").unwrap()))
                .collect();
            handles.into_iter().map(|handle| handle.join().unwrap()).collect()
        });
        assert!(resolved.iter().all(|path| path == &resolved[0]));
        assert!(resolved[0].starts_with(cache.path()) || resolved[0] == repo.path().join("bazel-out/bin/tool"));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "build\ncquery\n");

        // A different label is its own resolution.
        resolve("@tools//:lint").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "build\ncquery\nbuild\ncquery\n");

        // Changing a file that decides what the label resolves to invalidates
        // the remembered path; an unrelated file does not.
        std::fs::write(repo.path().join("README.md"), "unrelated\n").unwrap();
        resolve("@tools//:fmt").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 4);
        // A lockfile-only rewrite that does not mention this module still hits.
        std::fs::write(
            repo.path().join("MODULE.bazel.lock"),
            "{\"modules/tools/1\": \"initial\", \"other\": 1}\n",
        )
        .unwrap();
        resolve("@tools//:fmt").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 4);
        std::fs::write(
            repo.path().join("MODULE.bazel.lock"),
            "{\"modules/tools/1\": \"abc\"}\n",
        )
        .unwrap();
        resolve("@tools//:fmt").unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 6);
    }

    #[test]
    fn main_repository_tools_are_resolved_afresh_every_time() {
        // A tool built from this repository's own sources can change between
        // fix passes in ways no fixed input list captures, so it is rebuilt.
        let repo = tempfile::tempdir().unwrap();
        let builds = std::sync::atomic::AtomicUsize::new(0);
        for target in ["//tools:fmt", ":fmt", "@//tools:fmt", "@@//tools:fmt"] {
            let before = builds.load(std::sync::atomic::Ordering::SeqCst);
            for _ in 0..2 {
                resolve_bazel_target_executable_with(repo.path(), target, None, || {
                    let n = builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(PathBuf::from(format!("/out/fmt-{n}")))
                })
                .unwrap();
            }
            assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst) - before, 2, "{target}");
        }
        assert!(is_external_repository_label("@tools//:fmt"));
        assert!(is_external_repository_label("@@tools+//:fmt"));
    }

    #[test]
    fn a_failed_bazel_tool_resolution_is_retried_by_the_next_caller() {
        let repo = tempfile::tempdir().unwrap();
        let attempts = std::sync::atomic::AtomicUsize::new(0);
        let attempt = || {
            resolve_bazel_target_executable_with(repo.path(), "@tools//:flaky", None, || {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    bail!("`bazel build @tools//:flaky` failed (exit 1): boom")
                }
                Ok(PathBuf::from("/out/flaky"))
            })
        };
        assert!(attempt().unwrap_err().to_string().contains("boom"));
        assert_eq!(attempt().unwrap(), PathBuf::from("/out/flaky"));
        assert_eq!(attempt().unwrap(), PathBuf::from("/out/flaky"));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a_long_bazel_command_can_wait_for_tool_resolutions_to_finish() {
        let repo = tempfile::tempdir().unwrap();
        let tracker = ResolutionsInFlight::new();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let repo_root = repo.path();
        std::thread::scope(|scope| {
            // `move`: the channel ends used on the resolving thread are owned by it.
            let tracker_ref = &tracker;
            scope.spawn(move || {
                resolve_bazel_target_executable_with_tracker(
                    repo_root,
                    "@tools//:slow",
                    None,
                    tracker_ref,
                    CheckDeadline::new(60_000),
                    || {
                        started_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Ok(PathBuf::from("/out/slow"))
                    },
                )
                .unwrap()
            });
            started_rx.recv().unwrap();
            // The resolution is running: a bounded wait gives up rather than
            // reporting an idle state that is not there.
            assert!(!tracker.wait_idle(std::time::Duration::from_millis(20)));
            release_tx.send(()).unwrap();
            // Once it finishes, the wait returns.
            assert!(tracker.wait_idle(std::time::Duration::from_secs(60)));
        });
    }

    fn clear_resolved_tools_for(repo_root: &Path) {
        resolved_tools()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key, _| key.repo_root != repo_root);
    }

    #[cfg(unix)]
    #[test]
    fn a_cached_external_tool_is_served_without_asking_bazel() {
        let repo = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join(".bazelversion"), "9.3.3\n").unwrap();
        std::fs::write(repo.path().join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        std::fs::write(
            repo.path().join("MODULE.bazel.lock"),
            "{\"modules/tools/1\": \"initial\", \"other\": 0}\n",
        )
        .unwrap();
        let log = repo.path().join("bazel.log");
        let launcher = fake_bazel(repo.path(), &log);
        let resolve = || {
            resolve_bazel_target_executable_with(repo.path(), "@tools//:fmt", Some(cache.path()), || {
                build_and_locate_bazel_target(
                    repo.path(),
                    &launcher,
                    "@tools//:fmt",
                    "format/bazel",
                    CheckDeadline::new(60_000),
                )
            })
        };

        let first = resolve().unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "build\ncquery\n");
        assert!(first.starts_with(cache.path()), "first resolve stages into the cache");

        clear_resolved_tools_for(repo.path());
        let second = resolve().unwrap();
        assert_eq!(second, first);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "build\ncquery\n",
            "a warm content-keyed hit must not ask Bazel"
        );

        std::fs::write(
            repo.path().join("MODULE.bazel.lock"),
            "{\"modules/tools/1\": \"initial\", \"other\": 1}\n",
        )
        .unwrap();
        clear_resolved_tools_for(repo.path());
        resolve().unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            2,
            "an unrelated lockfile rewrite must still hit"
        );

        std::fs::write(
            repo.path().join("MODULE.bazel.lock"),
            "{\"modules/tools/1\": \"abc\"}\n",
        )
        .unwrap();
        clear_resolved_tools_for(repo.path());
        resolve().unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().lines().count(),
            4,
            "a lockfile change that touches this module must miss and rebuild"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_cached_tool_hit_does_not_block_a_waiting_aspect_build() {
        let repo = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let tracker = ResolutionsInFlight::new();
        std::fs::write(repo.path().join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        std::fs::write(repo.path().join("MODULE.bazel.lock"), "{}\n").unwrap();
        let log = repo.path().join("bazel.log");
        let launcher = fake_bazel(repo.path(), &log);
        resolve_bazel_target_executable_with_tracker(
            repo.path(),
            "@tools//:fmt",
            Some(cache.path()),
            &tracker,
            CheckDeadline::new(60_000),
            || {
                build_and_locate_bazel_target(
                    repo.path(),
                    &launcher,
                    "@tools//:fmt",
                    "format/bazel",
                    CheckDeadline::new(60_000),
                )
            },
        )
        .unwrap();
        assert_eq!(tracker.enters.load(std::sync::atomic::Ordering::SeqCst), 1);
        clear_resolved_tools_for(repo.path());

        resolve_bazel_target_executable_with_tracker(
            repo.path(),
            "@tools//:fmt",
            Some(cache.path()),
            &tracker,
            CheckDeadline::new(60_000),
            || panic!("cache hit must not call Bazel"),
        )
        .unwrap();
        assert_eq!(
            tracker.enters.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a cache hit must not count as a Bazel tool resolution in flight"
        );
    }

    #[test]
    fn resolution_inputs_digest_tracks_content_and_presence() {
        let repo = tempfile::tempdir().unwrap();
        let empty = bazel_resolution_inputs_sha256(repo.path());
        std::fs::write(repo.path().join("MODULE.bazel"), "").unwrap();
        let present_but_empty = bazel_resolution_inputs_sha256(repo.path());
        assert_ne!(empty, present_but_empty, "an empty file is not a missing file");
        std::fs::write(repo.path().join("MODULE.bazel"), "module()").unwrap();
        let edited = bazel_resolution_inputs_sha256(repo.path());
        assert_ne!(present_but_empty, edited);
        assert_eq!(
            edited,
            bazel_resolution_inputs_sha256(repo.path()),
            "stable for unchanged content"
        );
    }

    #[test]
    fn legacy_host_fallback_fails_closed() {
        let needs = BTreeMap::from([(
            "tool".into(),
            BinaryRequirement {
                default: BinaryBinding::Npm {
                    package: "tool".into(),
                    version: "1.0.0".into(),
                },
                fallback: Some(BinaryBinding::Path("/bin/true".into())),
            },
        )]);
        let error = resolve_all_with_npx(
            Path::new("/repo"),
            &needs,
            &toml::Value::Table(Default::default()),
            None,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("host PATH fallbacks are disabled"));
    }
}
