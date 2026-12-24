//! Host capability discovery: the capability vocabulary, and the probes
//! that populate it for a local or a remote host.
//!
//! Capabilities are opaque `key=value` strings compared by string equality
//! against a chore's `work_capability_requirements`
//! ([`crate::host_scheduling::select_host`]). Because the comparison is
//! exact, the *spelling* of a tag is load-bearing: a host reporting
//! `os=Darwin` and a requirement spelling it `os=macos` never match. The
//! normalizers below are therefore the single definition of that spelling,
//! shared by both probes so a local and a remote macOS host describe
//! themselves identically.
//!
//! That is not merely cosmetic. An empty capability set is indistinguishable
//! from "this host satisfies nothing": today `work_capability_requirements`
//! is usually empty, so the filter is a no-op and a zero-capability host is
//! still eligible for everything — but the moment any product, project, or
//! chore is tagged (`os=macos`, `gh-authed=true`), every remote host becomes
//! permanently ineligible, with no code path that could ever make it
//! eligible again. Discovery has to actually run on the far end.
//!
//! ## Installed drivers
//!
//! In addition to `os=` / `arch=` / `gh-authed=`, discovery records which
//! agent drivers a local launch can actually exec as `driver=<slug>` tags
//! (one per registered driver). Each driver declares how it locates that
//! binary ([`crate::driver::LocalBinaryLookup`]); the local probe uses the
//! same lookup so availability cannot drift from launch. Remote discovery
//! still probes the non-interactive PATH (`command -v <binary>`), matching
//! how a remote wrapper finds `$BOSS_DRIVER`. A host that has been probed
//! always also carries [`DRIVERS_PROBED_CAPABILITY`] so "never probed for
//! drivers" is distinguishable from "probed and found none".

use anyhow::{Context, Result};
use async_trait::async_trait;
use std::time::Instant;

use crate::ssh_transport::{SshOutput, SshTransport};

/// Minimal remote command surface used by capability discovery.
#[async_trait]
pub trait RemoteRunner: Send + Sync {
    fn host_id(&self) -> &str;
    async fn run(&self, argv: &[&str]) -> Result<SshOutput>;
}

#[async_trait]
impl RemoteRunner for SshTransport {
    fn host_id(&self) -> &str {
        &self.host_id
    }

    async fn run(&self, argv: &[&str]) -> Result<SshOutput> {
        SshTransport::run(self, argv).await
    }
}

/// Normalize `uname -s` output into the `os=` capability tag.
///
/// `Darwin` is spelled `macos` because that is what an operator writing a
/// requirement types; everything else passes through lowercased.
pub fn os_capability(uname_s: &str) -> String {
    match uname_s.trim().to_lowercase().as_str() {
        "darwin" => "os=macos".to_owned(),
        other => format!("os={other}"),
    }
}

/// Normalize `uname -m` output into the `arch=` capability tag.
///
/// `aarch64` (what Linux reports) and `arm64` (what macOS reports) are the
/// same machine; both are spelled `arm64`.
pub fn arch_capability(uname_m: &str) -> String {
    let arch = match uname_m.trim().to_lowercase().as_str() {
        "aarch64" => "arm64".to_owned(),
        other => other.to_owned(),
    };
    format!("arch={arch}")
}

/// The `gh-authed=` tag. Always emitted, in both the true and false form —
/// "we checked and it is not authed" is a genuinely useful capability, and
/// per the design it catches credential drift hours earlier than waiting
/// for a worker's `gh pr create` to fail.
pub fn gh_authed_capability(authed: bool) -> String {
    format!("gh-authed={authed}")
}

/// Re-exported from `boss_execution_contracts`.
pub use boss_execution_contracts::driver_capability;

/// Re-exported from `boss_execution_contracts`.
pub use boss_execution_contracts::DRIVERS_PROBED_CAPABILITY;

/// Same executable-file predicate launch uses for bundled and override paths.
pub(crate) use crate::driver::is_executable_file;

/// `(slug, binary)` pairs the remote driver probe checks. Source of truth is
/// the engine's registered drivers — the candidate set is whatever this
/// binary can launch, not a hand-maintained list that drifts when a driver
/// is added. Remote detection is a PATH probe per binary; local detection
/// uses each driver's [`crate::driver::LocalBinaryLookup`].
pub fn registered_driver_binaries() -> Vec<(&'static str, &'static str)> {
    registered_driver_binaries_in(&crate::driver::DriverRegistry::default())
}

/// Registry-parameterised form of [`registered_driver_binaries`].
pub(crate) fn registered_driver_binaries_in(
    registry: &crate::driver::DriverRegistry,
) -> Vec<(&'static str, &'static str)> {
    let mut pairs: Vec<(&'static str, &'static str)> = registry
        .slugs()
        .filter_map(|slug| registry.get(slug).map(|d| (slug, d.descriptor().binary)))
        .collect();
    // Stable order so probe argv sequences (and tests that stub them) are
    // deterministic across HashMap iteration.
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs
}

/// Probe a remote host over its already-open ssh control master and return
/// the capabilities it reports.
///
/// Mirrors the local probe's shape exactly ([`os_capability`],
/// [`arch_capability`], [`gh_authed_capability`], driver probes) so the two
/// hosts are described in the same vocabulary.
///
/// Failure policy, which is deliberately not uniform:
///
/// - A probe that *runs* and reports something unusable (a `uname` that
///   exits non-zero or prints nothing) is logged and its tag is skipped,
///   matching the local probe. A missing `arch=` is a gap, not a reason to
///   refuse the host.
/// - `gh auth status` exiting non-zero is not a failure at all — it is the
///   `gh-authed=false` answer, and it is recorded as such.
/// - A driver binary that is not on the remote PATH simply omits that
///   `driver=` tag; the probe always records [`DRIVERS_PROBED_CAPABILITY`]
///   so absence is not confused with "never checked".
/// - A probe that cannot run at all (ssh transport error) fails the whole
///   discovery. The caller registers hosts, and a host we cannot talk to
///   must not be persisted as enabled and healthy on the strength of an
///   empty capability set.
///
/// Nothing here defaults or fabricates a capability: an absent tag means
/// the probe genuinely did not answer (or, for drivers, the binary was
/// not found).
pub async fn discover_remote_capabilities(transport: &impl RemoteRunner) -> Result<Vec<String>> {
    let mut caps = Vec::new();

    match probe_line(transport, &["uname", "-s"]).await? {
        Some(raw) => caps.push(os_capability(&raw)),
        None => tracing::warn!(
            host_id = transport.host_id(),
            "host_capability_probe: remote `uname -s` gave no answer; os= capability not set"
        ),
    }

    match probe_line(transport, &["uname", "-m"]).await? {
        Some(raw) => caps.push(arch_capability(&raw)),
        None => tracing::warn!(
            host_id = transport.host_id(),
            "host_capability_probe: remote `uname -m` gave no answer; arch= capability not set"
        ),
    }

    // Runs on the remote host against the remote host's own credentials, so
    // unlike the local probe it does not spend from this machine's shared
    // `gh` budget and is not routed through `boss_gh_telemetry`.
    let gh = transport
        .run(&["gh", "auth", "status"])
        .await
        .with_context(|| format!("probing `gh auth status` on host {}", transport.host_id()))?;
    caps.push(gh_authed_capability(gh.success()));

    caps.extend(discover_remote_driver_capabilities(transport).await?);

    Ok(caps)
}

/// Probe registered driver binaries on a remote host. Always appends
/// [`DRIVERS_PROBED_CAPABILITY`] after the per-driver tags so a host that
/// has none is still marked as having been checked.
pub async fn discover_remote_driver_capabilities(transport: &impl RemoteRunner) -> Result<Vec<String>> {
    let mut caps = Vec::new();
    for (slug, binary) in registered_driver_binaries() {
        // `command -v` is POSIX and matches how the remote wrapper finds
        // the binary at launch time (`command -v "$BOSS_DRIVER"`).
        match probe_command_on_path(transport, binary).await? {
            true => caps.push(driver_capability(slug)),
            false => tracing::debug!(
                host_id = transport.host_id(),
                driver = slug,
                binary,
                "host_capability_probe: remote driver binary not on PATH"
            ),
        }
    }
    caps.push(DRIVERS_PROBED_CAPABILITY.to_owned());
    Ok(caps)
}

/// Probe registered driver binaries on the local host (same vocabulary as
/// the remote probe). Used by local auto-capability refresh.
pub fn discover_local_driver_capabilities() -> Vec<String> {
    let registry = crate::driver::DriverRegistry::default();
    discover_local_driver_capabilities_in(&registry, |slug| local_slug_available(&registry, slug))
}

/// Whether a local launch of `slug` can exec the binary its driver declared.
pub fn local_driver_slug_available(slug: &str) -> bool {
    let registry = crate::driver::DriverRegistry::default();
    local_driver_slug_available_in(&registry, slug)
}

/// Registry-parameterised form of [`local_driver_slug_available`].
pub fn local_driver_slug_available_in(registry: &crate::driver::DriverRegistry, slug: &str) -> bool {
    local_slug_available(registry, slug)
}

/// Whether a local launch of `slug` can exec the binary its driver declared.
fn local_slug_available(registry: &crate::driver::DriverRegistry, slug: &str) -> bool {
    let Some(driver) = registry.get(slug) else {
        return false;
    };
    let started = Instant::now();
    let found = driver.local_binary_lookup().is_available(local_command_on_path);
    tracing::info!(
        driver = slug,
        binary = driver.descriptor().binary,
        found,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "host_capability_probe: local driver probe complete",
    );
    found
}

fn discover_local_driver_capabilities_in(
    registry: &crate::driver::DriverRegistry,
    lookup: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut slugs: Vec<&str> = registry.slugs().collect();
    slugs.sort_unstable();
    let mut caps = Vec::new();
    for slug in slugs {
        let binary = registry.get(slug).map(|d| d.descriptor().binary).unwrap_or("");
        if lookup(slug) {
            caps.push(driver_capability(slug));
        } else {
            tracing::debug!(
                driver = slug,
                binary,
                "host_capability_probe: local driver binary not available"
            );
        }
    }
    caps.push(DRIVERS_PROBED_CAPABILITY.to_owned());
    caps
}

#[cfg(test)]
fn discover_local_driver_capabilities_with(lookup: impl Fn(&str) -> bool) -> Vec<String> {
    discover_local_driver_capabilities_in(&crate::driver::DriverRegistry::default(), lookup)
}

/// Run a probe that is expected to print one line, returning `None` when it
/// exits non-zero or prints nothing. Transport errors propagate — see the
/// failure policy on [`discover_remote_capabilities`].
async fn probe_line(transport: &impl RemoteRunner, argv: &[&str]) -> Result<Option<String>> {
    let out = transport
        .run(argv)
        .await
        .with_context(|| format!("probing {argv:?} on host {}", transport.host_id()))?;
    if !out.success() {
        return Ok(None);
    }
    let text = out.stdout.trim().to_owned();
    Ok((!text.is_empty()).then_some(text))
}

/// `true` when `binary` is invocable on the remote's non-interactive PATH.
/// Transport errors propagate (a host we cannot talk to fails discovery);
/// a non-zero `command -v` is a clean "not installed" answer.
async fn probe_command_on_path(transport: &impl RemoteRunner, binary: &str) -> Result<bool> {
    let out = transport
        .run(&["command", "-v", binary])
        .await
        .with_context(|| format!("probing `command -v {binary}` on host {}", transport.host_id()))?;
    Ok(out.success() && !out.stdout.trim().is_empty())
}

/// Local equivalent of [`probe_command_on_path`]. The probe starts the same
/// interactive login shell and sanitized PATH seed as the tmux worker
/// launcher, so shell-profile PATH additions resolve identically. The caller's
/// ambient PATH never participates, though the shell and its profile selection
/// still come from the process environment as they do for a pane.
fn local_command_on_path(binary: &str) -> bool {
    local_command_on_path_with(&crate::spawn_flow::WorkerPaneLaunch::from_environment(), binary)
}

fn local_command_on_path_with(pane_launch: &crate::spawn_flow::WorkerPaneLaunch, binary: &str) -> bool {
    // Reject anything that would break out of the `command -v` form. Driver
    // binaries are registry-owned static strings today; defend anyway.
    if binary.is_empty() || binary.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"') {
        return false;
    }
    let script = format!("command -v {binary} >/dev/null 2>&1");
    let started = Instant::now();
    let found = local_command_on_path_inner(pane_launch, binary, &script);
    tracing::debug!(
        %binary,
        found,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "host_capability_probe: local PATH probe complete",
    );
    found
}

/// The probe itself: spawn `script` in the pane login shell and wait, bounded.
fn local_command_on_path_inner(pane_launch: &crate::spawn_flow::WorkerPaneLaunch, binary: &str, script: &str) -> bool {
    let mut command = pane_launch.login_shell_command(script);
    // The probe runs a login shell, whose profile can legitimately do small
    // amounts of setup. Keep it bounded, but allow enough time for the same
    // pane-login setup that worker launch uses.
    match boss_command_runner::output_blocking_timeout(&mut command, std::time::Duration::from_secs(10)) {
        Ok(output) => output.status.success(),
        Err(error) => {
            tracing::warn!(%binary, %error, "local driver capability probe failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    struct FakeRunner {
        outputs: Mutex<VecDeque<Result<SshOutput>>>,
    }

    impl FakeRunner {
        fn new(outputs: Vec<Result<SshOutput>>) -> Self {
            Self {
                outputs: Mutex::new(outputs.into()),
            }
        }
    }

    #[async_trait]
    impl RemoteRunner for FakeRunner {
        fn host_id(&self) -> &str {
            "fake"
        }

        async fn run(&self, _argv: &[&str]) -> Result<SshOutput> {
            self.outputs.lock().unwrap().pop_front().expect("unexpected command")
        }
    }

    fn output(status: i32, stdout: &str) -> Result<SshOutput> {
        Ok(SshOutput {
            status,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    /// Stdout sequence for the three base probes + one answer per registered
    /// driver binary (`command -v`), in the order
    /// [`discover_remote_capabilities`] issues them.
    fn base_plus_drivers(
        uname_s: Result<SshOutput>,
        uname_m: Result<SshOutput>,
        gh: Result<SshOutput>,
        driver_present: &[bool],
    ) -> Vec<Result<SshOutput>> {
        let pairs = registered_driver_binaries();
        assert_eq!(
            driver_present.len(),
            pairs.len(),
            "test must supply one presence bit per registered driver ({:?})",
            pairs.iter().map(|(s, _)| *s).collect::<Vec<_>>()
        );
        let mut outs = vec![uname_s, uname_m, gh];
        for present in driver_present {
            outs.push(if *present {
                output(0, "/usr/local/bin/driver\n")
            } else {
                output(1, "")
            });
        }
        outs
    }

    #[test]
    fn darwin_is_spelled_macos() {
        assert_eq!(os_capability("Darwin"), "os=macos");
    }

    #[test]
    fn os_tag_is_lowercased_and_trimmed() {
        assert_eq!(os_capability("  Linux\n"), "os=linux");
    }

    #[test]
    fn aarch64_and_arm64_collapse_to_one_spelling() {
        // The same machine reports these two names depending on the OS; a
        // requirement written against one must match a host reporting the
        // other.
        assert_eq!(arch_capability("aarch64"), "arch=arm64");
        assert_eq!(arch_capability("arm64"), "arch=arm64");
    }

    #[test]
    fn arch_tag_is_lowercased_and_trimmed() {
        assert_eq!(arch_capability(" X86_64 \n"), "arch=x86_64");
    }

    #[test]
    fn gh_authed_is_reported_in_both_directions() {
        // `false` is an answer, not an absence — the point of the tag is to
        // make credential drift visible before a worker's `gh pr create`
        // discovers it.
        assert_eq!(gh_authed_capability(true), "gh-authed=true");
        assert_eq!(gh_authed_capability(false), "gh-authed=false");
    }

    #[test]
    fn driver_capability_uses_key_value_shape() {
        assert_eq!(driver_capability("codex"), "driver=codex");
    }

    #[test]
    fn registered_driver_binaries_covers_built_ins_in_sorted_order() {
        let registry = crate::driver::DriverRegistry::default();
        let pairs = registered_driver_binaries();
        let slugs: Vec<&str> = pairs.iter().map(|(s, _)| *s).collect();
        let mut expected: Vec<&str> = registry.slugs().collect();
        expected.sort_unstable();
        assert_eq!(slugs, expected, "probe set is every registered slug, sorted");
        for (slug, binary) in &pairs {
            let driver = registry.require(slug).expect("slug came from the registry");
            assert_eq!(*binary, driver.descriptor().binary, "{slug}");
        }
    }

    #[tokio::test]
    async fn records_gh_auth_failure_as_false() {
        let n = registered_driver_binaries().len();
        let present = vec![false; n];
        let runner = FakeRunner::new(base_plus_drivers(
            output(0, "Darwin\n"),
            output(0, "arm64\n"),
            output(1, ""),
            &present,
        ));
        assert_eq!(
            discover_remote_capabilities(&runner).await.unwrap(),
            vec![
                "os=macos".to_owned(),
                "arch=arm64".to_owned(),
                "gh-authed=false".to_owned(),
                DRIVERS_PROBED_CAPABILITY.to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn skips_unusable_uname_answers_but_keeps_other_capabilities() {
        let n = registered_driver_binaries().len();
        let present = vec![false; n];
        let runner = FakeRunner::new(base_plus_drivers(
            output(1, ""),
            output(0, "x86_64\n"),
            output(0, ""),
            &present,
        ));
        assert_eq!(
            discover_remote_capabilities(&runner).await.unwrap(),
            vec![
                "arch=x86_64".to_owned(),
                "gh-authed=true".to_owned(),
                DRIVERS_PROBED_CAPABILITY.to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn records_installed_drivers_as_capabilities() {
        let pairs = registered_driver_binaries();
        // Mark only "claude" present, whatever index it lands at.
        let present: Vec<bool> = pairs.iter().map(|(slug, _)| *slug == "claude").collect();
        let runner = FakeRunner::new(base_plus_drivers(
            output(0, "Darwin\n"),
            output(0, "arm64\n"),
            output(0, ""),
            &present,
        ));
        let caps = discover_remote_capabilities(&runner).await.unwrap();
        assert!(caps.contains(&"os=macos".to_owned()));
        assert!(caps.contains(&"arch=arm64".to_owned()));
        assert!(caps.contains(&"gh-authed=true".to_owned()));
        assert!(caps.contains(&"driver=claude".to_owned()));
        assert!(!caps.iter().any(|c| c == "driver=codex"));
        assert!(caps.contains(&DRIVERS_PROBED_CAPABILITY.to_owned()));
    }

    #[tokio::test]
    async fn drivers_probed_marker_is_emitted_even_when_no_driver_is_installed() {
        let n = registered_driver_binaries().len();
        let runner = FakeRunner::new(base_plus_drivers(
            output(0, "Linux\n"),
            output(0, "x86_64\n"),
            output(0, ""),
            &vec![false; n],
        ));
        let caps = discover_remote_capabilities(&runner).await.unwrap();
        assert!(
            !caps.iter().any(|c| c.starts_with("driver=")),
            "no driver= tags when nothing is installed, got {caps:?}"
        );
        assert!(
            caps.contains(&DRIVERS_PROBED_CAPABILITY.to_owned()),
            "probed-with-none must still carry the marker so it is not \
             confused with never-probed, got {caps:?}"
        );
    }

    #[test]
    fn local_driver_probe_does_not_fabricate_missing_drivers() {
        let caps = discover_local_driver_capabilities_with(|_| false);
        assert_eq!(caps, vec![DRIVERS_PROBED_CAPABILITY.to_owned()]);
    }

    #[test]
    fn local_driver_probe_keys_on_slug_not_binary_name() {
        let caps = discover_local_driver_capabilities_with(|slug| slug == "bedrock");
        assert!(caps.contains(&"driver=bedrock".to_owned()), "got {caps:?}");
        assert!(!caps.contains(&"driver=claude".to_owned()), "got {caps:?}");
        assert!(caps.contains(&DRIVERS_PROBED_CAPABILITY.to_owned()), "got {caps:?}");
    }

    #[test]
    fn harness_off_bedrock_probes_the_codex_binary() {
        let _guard = crate::driver::test_support::bedrock_opencode_override(false);
        let registry = crate::driver::DriverRegistry::default();
        let driver = registry.get("bedrock").expect("bedrock is registered");
        let lookup = driver.local_binary_lookup();
        assert_eq!(lookup, crate::driver::LocalBinaryLookup::Path("codex"));
        assert!(
            lookup.is_available_with(|name| name == "codex", |_| true),
            "harness-off Bedrock is available when only Codex is on PATH"
        );
        assert!(
            !lookup.is_available_with(|name| name == "opencode", |_| true),
            "harness-off Bedrock must not treat a PATH opencode copy as Codex"
        );
        let pairs = registered_driver_binaries_in(&registry);
        assert_eq!(
            pairs
                .iter()
                .find(|(slug, _)| *slug == "bedrock")
                .map(|(_, binary)| *binary),
            Some("codex")
        );
    }

    #[test]
    fn harness_on_bedrock_ignores_a_path_copy_of_either_harness() {
        let _guard = crate::driver::test_support::bedrock_opencode_override(true);
        let registry = crate::driver::DriverRegistry::default();
        let lookup = registry
            .get("bedrock")
            .expect("bedrock is registered")
            .local_binary_lookup();
        assert!(matches!(lookup, crate::driver::LocalBinaryLookup::Bundled { .. }));
        assert!(
            !lookup.is_available_with(|_| true, |_| false),
            "harness-on Bedrock must not treat a PATH copy as the bundled runtime"
        );
    }

    /// Writes an executable test script through a child shell so this test
    /// process never opens the file for writing. Otherwise a sibling thread's
    /// `fork()` can briefly inherit that write fd before `execve()`, causing
    /// Linux to reject executing the script with `ETXTBSY` ("Text file busy").
    fn write_executable_script(path: &std::path::Path, contents: &str) {
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" > "$1""#, "sh"])
            .arg(path)
            .arg(contents)
            .status()
            .expect("failed to write executable test script via /bin/sh");
        assert!(status.success(), "writing executable test script failed: {status}");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn local_driver_probe_uses_the_pane_login_shell_for_profile_only_binaries() {
        let temp = tempfile::tempdir().unwrap();
        let profile_bin = temp.path().join("profile-bin");
        fs::create_dir(&profile_bin).unwrap();
        let driver = profile_bin.join("profile-only-driver");
        write_executable_script(&driver, "#!/bin/sh\nexit 0\n");

        // This test shell models the worker pane's login-shell phase: it
        // receives only the launcher seed, then a profile prepends the driver
        // directory before evaluating the requested command. Consume both
        // `-l` and `-i` here — forwarding `-i` to the inner `/bin/sh` makes
        // that shell interactive, so it can source the builder's rc files
        // (or wait on a TTY) and blow the probe's timeout.
        // A script rather than zsh-specific setup keeps the regression
        // portable to the Linux Bazel test environment too.
        //
        // Both this outer login shell and the inner `/bin/sh` it execs need
        // protecting: the whole script is started with the test process's
        // full inherited environment (only PATH is overridden), so a
        // `BASH_FUNC_*%%` export from a dev-tool shell hook (rbenv, nvm,
        // direnv, ...) can import a same-named shell *function* that shadows
        // a POSIX builtin like `test` or `command` for the duration of that
        // one process — before this script ever reaches the `env -i` line
        // that scrubs the inner shell's environment. `unset -f` is itself a
        // POSIX special builtin, so it cannot be shadowed the same way, and
        // running it first reliably restores `test`/`command` as builtins
        // before the `-l`/`-i`/PATH guards below rely on them. Pinning the
        // environment here means a failure can only mean the probe itself
        // regressed, never that some agent happened to have a different
        // shell setup that run.
        let login_shell = temp.path().join("profile-login-shell");
        write_executable_script(
            &login_shell,
            &format!(
                "#!/bin/sh\n\
                 unset -f test command\n\
                 test \"$1\" = -l || exit 41\n\
                 test \"$2\" = -i || exit 42\n\
                 test \"$PATH\" = \"{}\" || exit 43\n\
                 shift 2\n\
                 exec env -i PATH=\"{}:$PATH\" /bin/sh \"$@\"\n",
                crate::spawn_flow::WORKER_SANITIZED_PATH,
                profile_bin.display(),
            ),
        );

        let pane_launch = crate::spawn_flow::WorkerPaneLaunch::with_login_shell(login_shell);
        assert_eq!(pane_launch.path_env().value, crate::spawn_flow::WORKER_SANITIZED_PATH);
        assert!(
            pane_launch
                .tmux_command("exec profile-only-driver")
                .contains(" -l -i -c "),
            "the tmux launcher must use the same interactive login shell mode as the probe"
        );
        // `local_command_on_path_with` only propagates `status.success()`, so
        // a bare `assert!` on it below cannot tell a precondition failure
        // (the fake shell's 41/42/43 sentinels) apart from a genuine
        // `command -v` regression or a probe timeout. Run the same script
        // once directly and assert on its actual exit code first, so a
        // precondition break is reported by its own distinct message
        // instead of collapsing into the generic assertion.
        let precondition_status = pane_launch
            .login_shell_command("command -v profile-only-driver")
            .status()
            .expect("could not run the fake login shell directly");
        match precondition_status.code() {
            Some(0) => {}
            Some(41) => panic!("fake login shell did not receive `-l` as its first argument"),
            Some(42) => panic!("fake login shell did not receive `-i` as its second argument"),
            Some(43) => panic!(
                "fake login shell did not receive the sanitized PATH seed ({})",
                crate::spawn_flow::WORKER_SANITIZED_PATH
            ),
            other => panic!(
                "fake login shell exited with unexpected status {other:?} \
                 (not a 41/42/43 precondition sentinel — this is a genuine \
                 driver-resolution regression, not a broken test fixture)"
            ),
        }

        assert!(
            local_command_on_path_with(&pane_launch, "profile-only-driver"),
            "the probe must resolve binaries added by the pane login shell's profile"
        );
    }

    #[tokio::test]
    async fn transport_error_fails_discovery() {
        let runner = FakeRunner::new(vec![Err(anyhow::anyhow!("connection reset"))]);
        let err = discover_remote_capabilities(&runner).await.unwrap_err();
        assert!(err.to_string().contains("probing [\"uname\", \"-s\"] on host fake"));
    }
}
