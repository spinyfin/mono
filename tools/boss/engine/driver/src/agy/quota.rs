//! Provider usage via the vendor CLI and the owner-seeded private token.
//! See `tools/boss/docs/agy-worker-credentials.md`.
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;

use super::environment::{AgyProcessEnvironment, run_agy_bounded};
use super::home::{
    CREDENTIAL_PROBE_RUN_ID, QUOTA_PROBE_RUN_ID, agy_homes_root, agy_run_container_for_run,
    provision_credential_probe_home, provision_quota_home, reclaim_quota_probe_container,
};
use super::{probe_capture, probe_isolation};

/// Sanitized transport failure for admission callers. Never retains CLI text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaProbeError {
    Authentication,
    Network,
    Exhausted { reset_epoch_s: Option<i64> },
    Unknown,
}

impl std::fmt::Display for QuotaProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "agy quota command failed; check agy sign-in")
    }
}
impl std::error::Error for QuotaProbeError {}

fn classify_probe_error(text: &str) -> QuotaProbeError {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    if let Some(signal) = super::classify_error::extract_agy_provider_limit(text, now) {
        return QuotaProbeError::Exhausted {
            reset_epoch_s: signal.reset_epoch_s,
        };
    }
    let lower = text.to_ascii_lowercase();
    if [
        "unauthenticated",
        "authentication required",
        "authentication failed",
        "invalid_grant",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return QuotaProbeError::Authentication;
    }
    if matches!(
        super::classify_error::classify_agy_error(text),
        crate::WorkerErrorClass::Transient | crate::WorkerErrorClass::EligibilityServiceFailure
    ) {
        return QuotaProbeError::Network;
    }
    QuotaProbeError::Unknown
}

// A timed-out cache reader must not start a second CLI in the same home
// while its blocking probe is still being reaped.
static PROBE_LOCK: Mutex<()> = Mutex::new(());
static CREDENTIAL_PROBE_LOCK: Mutex<()> = Mutex::new(());

/// Out-of-band credential recovery probe: exercises the same credential seeding
/// and `agy models` authentication check as worker provisioning, rather than
/// `/usage`, so recovery agrees with launch admission and cannot flap.
pub fn probe_credentials() -> anyhow::Result<()> {
    let _guard = CREDENTIAL_PROBE_LOCK
        .try_lock()
        .map_err(|_| anyhow::anyhow!("agy credential probe already running"))?;
    let homes_root = agy_homes_root();
    std::fs::create_dir_all(&homes_root)?;
    let workspace = homes_root.join("quota-workspace");
    crate::runtime_location::outside_checkout(&workspace)?;
    std::fs::create_dir_all(&workspace)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(homes_root.join("credential-probe.lock"))?;
    lock.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => anyhow::anyhow!("agy credential probe already running"),
        std::fs::TryLockError::Error(error) => anyhow::Error::new(error).context("locking agy credential probe"),
    })?;
    let container = agy_run_container_for_run(CREDENTIAL_PROBE_RUN_ID)?;
    reclaim_quota_probe_container(&container)?;
    let result = provision_credential_probe_home(&workspace).map(|_| ());
    let cleanup = reclaim_quota_probe_container(&container);
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err).context("Could not reclaim agy credential probe home"),
    }
}

/// No worker slot or model turn: /usage is a local print-mode command.
/// Errors deliberately omit CLI output, which can contain account details.
pub fn usage_json() -> anyhow::Result<String> {
    quota(None, &|| false).map(|output| output.usage_json)
}

/// Standalone evidence capture; the caller has prepared an isolated directory.
/// `/usage` is local and may report no observed model even with `--model`.
pub fn probe(evidence: &Path, model: Option<&str>) -> anyhow::Result<String> {
    probe_capture::model_identity(evidence, None, model)?;
    let output = quota(Some((evidence, model)), &|| true)?;
    probe_capture::write_private_evidence(
        &evidence.join("credit-preference.json"),
        serde_json::to_string(&output.credits_enabled)?,
    )?;
    Ok(boss_engine_live_status_redact::redact_text(&output.usage_json))
}

/// Separate local-command responses; a failed credits read never loses quota.
#[derive(serde::Serialize)]
pub struct QuotaOutput {
    pub usage_json: String,
    pub credits_json: Option<String>,
    pub credits_enabled: Option<bool>,
}

/// Read credits only while the live engine switch is enabled. The callback is
/// checked before the second command and after it, including in-flight toggles.
pub fn quota_json(credit_aware: impl Fn() -> bool) -> anyhow::Result<QuotaOutput> {
    quota(None, &credit_aware)
}

fn quota(capture: Option<(&Path, Option<&str>)>, credit_aware: &dyn Fn() -> bool) -> anyhow::Result<QuotaOutput> {
    let _guard = PROBE_LOCK
        .try_lock()
        .map_err(|_| anyhow::anyhow!("agy quota check already running"))?;
    let workspace = agy_homes_root().join("quota-workspace");
    crate::runtime_location::outside_checkout(&workspace)?;
    std::fs::create_dir_all(&workspace)?;
    quota_in(&workspace, capture, credit_aware)
}

fn quota_in(
    workspace: &Path,
    capture: Option<(&Path, Option<&str>)>,
    credit_aware: &dyn Fn() -> bool,
) -> anyhow::Result<QuotaOutput> {
    let homes_root = agy_homes_root();
    std::fs::create_dir_all(&homes_root)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(homes_root.join("quota-probe.lock"))?;
    lock.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => anyhow::anyhow!("agy quota check already running"),
        std::fs::TryLockError::Error(error) => anyhow::Error::new(error).context("locking agy quota probe"),
    })?;
    let container = agy_run_container_for_run(QUOTA_PROBE_RUN_ID)?;
    reclaim_quota_probe_container(&container)?;
    let runtime = match provision_quota_home(workspace, credit_aware()) {
        Ok(runtime) => runtime,
        Err(err) => {
            let err = match capture {
                Some((evidence, _)) => probe_capture::retain_provision_failure(evidence, QUOTA_PROBE_RUN_ID, err),
                None => err,
            };
            let _ = reclaim_quota_probe_container(&container);
            return Err(err);
        }
    };
    let result = (|| {
        if let Some((evidence, _)) = capture {
            probe_capture::metadata(evidence, &runtime)?;
        }
        let attempts = runtime.control_dir.join("tool-attempts.log");
        probe_isolation::install_standard_fail_closed_posture(
            &runtime,
            workspace,
            &runtime.session_settings_path,
            "true",
            &attempts,
        )?;
        let environment = AgyProcessEnvironment::resolve(
            &runtime.process_home,
            &runtime.log_file,
            &runtime.session_settings_path,
            runtime.agy_binary.clone(),
        )?;
        // Capture before the CLI normalizes false/default values out of its file.
        let credits_enabled = credit_aware()
            .then(|| super::credit_preference::read_session(&runtime.control_dir))
            .flatten();
        let usage_json = local_command(&environment, workspace, capture, "usage")?;
        let credits_json = if credit_aware() {
            match local_command(&environment, workspace, capture, "credits") {
                Ok(output) => Some(output),
                Err(_) => {
                    tracing::warn!("agy credit balance unknown: credits command failed");
                    None
                }
            }
        } else {
            None
        };
        let enabled = credit_aware();
        Ok(QuotaOutput {
            usage_json,
            credits_json: enabled.then_some(credits_json).flatten(),
            credits_enabled: enabled.then_some(credits_enabled).flatten(),
        })
    })();
    let cleanup = reclaim_quota_probe_container(&container);
    match (result, cleanup) {
        (Ok(output), Ok(())) => Ok(output),
        (Err(err), _) => Err(err),
        (Ok(_), Err(err)) => Err(err).context("Could not reclaim agy quota home"),
    }
}

fn local_command(
    environment: &AgyProcessEnvironment,
    workspace: &Path,
    capture: Option<(&Path, Option<&str>)>,
    name: &str,
) -> anyhow::Result<String> {
    let evidence_prefix = if name == "usage" { "quota" } else { name };
    let command_file = if name == "usage" {
        "command.txt".to_owned()
    } else {
        format!("{name}-command.txt")
    };
    let mut command = Command::new(environment.agy_binary());
    command
        .args(environment.launch_args())
        .arg("--settings")
        .arg(environment.session_settings_path())
        .args(["--print", &format!("/{name}"), "--output-format", "json"])
        .current_dir(workspace)
        .stdin(Stdio::null());
    environment.apply_to_command(&mut command);
    if let Some((evidence, model)) = capture {
        probe_capture::apply_model(&mut command, model);
        probe_capture::write_private_evidence(&evidence.join(command_file), format!("{command:?}\n"))?;
    }
    let output = run_agy_bounded(&mut command, Duration::from_secs(20));
    if let Some((evidence, model)) = capture {
        probe_capture::model_identity(evidence, Some(environment.process_home()), model)?;
        if let Ok(output) = &output {
            probe_capture::write_output(evidence, evidence_prefix, output)?;
        }
        if environment.log_file().exists() {
            probe_capture::write_private_evidence(
                &evidence.join(format!("{evidence_prefix}.log")),
                boss_engine_live_status_redact::redact_text(&std::fs::read_to_string(environment.log_file())?),
            )?;
        }
    }
    let output = output.map_err(|_| anyhow::anyhow!("agy quota command failed or timed out"))?;
    if !output.status.success() {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Err(classify_probe_error(&text).into());
    }
    String::from_utf8(output.stdout).map_err(|_| anyhow::anyhow!("agy quota output was not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::super::environment::{AGY_BIN_ENV, AGY_SKIP_BINARY_ASSERT_ENV};
    use super::super::home::{AGY_HOMES_ROOT_ENV, AGY_SKIP_POSTURE_ASSERT_ENV};
    use super::super::test_environment::{EnvGuard, env_for_provision_with_home_override, transcript_store_for};
    use super::*;

    #[test]
    fn admission_failures_are_typed_without_provider_text() {
        assert_eq!(
            classify_probe_error("UNAUTHENTICATED: secret"),
            QuotaProbeError::Authentication
        );
        assert_eq!(
            classify_probe_error("connection refused: secret"),
            QuotaProbeError::Network
        );
        assert_eq!(classify_probe_error("unrecognized secret"), QuotaProbeError::Unknown);
        assert!(matches!(
            classify_probe_error("RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 2h."),
            QuotaProbeError::Exhausted { reset_epoch_s: Some(_) }
        ));
        assert!(!format!("{:?}", classify_probe_error("UNAUTHENTICATED: secret")).contains("secret"));
    }

    fn leftover_probe_paths(homes: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        (
            homes.join(QUOTA_PROBE_RUN_ID),
            transcript_store_for(homes).join(QUOTA_PROBE_RUN_ID),
        )
    }

    #[test]
    fn usage_runs_only_in_scoped_home_with_keychain_bridge_and_deletes_the_container() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host = tmp.path().join("host");
        let keychain = host.join(crate::scoped_home::LOGIN_KEYCHAIN_LEAF);
        std::fs::create_dir_all(keychain.parent().unwrap()).unwrap();
        std::fs::write(&keychain, "dummy").unwrap();
        let _home = crate::test_support::home_override(&host);
        let homes = tmp.path().join("homes");
        let _env = env_for_provision_with_home_override(&homes);
        std::fs::create_dir_all(homes.join("bin")).unwrap();
        crate::hook_guards::write_executable(
            &homes.join("bin/agy"),
            r#"#!/bin/sh
test -L "$HOME/Library/Keychains/login.keychain-db" || exit 1
test "$AGY_CLI_DISABLE_AUTO_UPDATE" = true || exit 2
test "$AGY_CLI_HIDE_ACCOUNT_INFO" = true || exit 3
case "$HOME" in */quota-probe/process-home) ;; *) exit 4;; esac
settings=
print=
format=
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings=$2; shift 2 ;;
    --print) print=$2; shift 2 ;;
    --output-format) format=$2; shift 2 ;;
    --log-file|--add-dir) shift 2 ;;
    *) exit 5 ;;
  esac
done
test "$print" = /usage || exit 5
test "$format" = json || exit 5
test -n "$settings" || exit 6
grep -q '"agentMode": ""' "$settings" || exit 7
grep -q '"toolPermission": "request-review"' "$settings" || exit 8
grep -q 'PreToolUse' "$HOME/.gemini/config/hooks.json" || exit 9
grep -q '/bin/cat' "$HOME/.gemini/config/hooks.json" || exit 10
grep -q 'exit 2' "$HOME/.gemini/config/hooks.json" || exit 11
printf '%s' '{"status":"SUCCESS","num_turns":0}'
"#,
        )
        .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(usage_json().unwrap(), r#"{"status":"SUCCESS","num_turns":0}"#);
        eprintln!(
            "Antigravity scoped fixture: operations=1, elapsed={:?}",
            started.elapsed()
        );
        let (container, transcripts) = leftover_probe_paths(&homes);
        assert!(
            !container.exists(),
            "quota container must be deleted: {}",
            container.display()
        );
        assert!(
            !transcripts.exists(),
            "quota probe must not leave a transcript-store entry: {}",
            transcripts.display()
        );
        assert_eq!(std::fs::read_to_string(keychain).unwrap(), "dummy");
    }

    #[test]
    fn credits_use_the_same_isolated_zero_turn_transport_and_live_switch() {
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("host");
        let keychain = host.join(crate::scoped_home::LOGIN_KEYCHAIN_LEAF);
        std::fs::create_dir_all(keychain.parent().unwrap()).unwrap();
        std::fs::write(keychain, "dummy").unwrap();
        let preference = host.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(preference.parent().unwrap()).unwrap();
        std::fs::write(&preference, r#"{"useG1Credits":true,"secret":"never-copy"}"#).unwrap();
        let _home = crate::test_support::home_override(&host);
        let homes = tmp.path().join("homes");
        let _env = env_for_provision_with_home_override(&homes);
        std::fs::create_dir_all(homes.join("bin")).unwrap();
        crate::hook_guards::write_executable(&homes.join("bin/agy"), r#"#!/bin/sh
case "$HOME" in */quota-probe/process-home) ;; *) exit 1;; esac
settings=
print=
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings=$2; shift 2 ;;
    --print) print=$2; shift 2 ;;
    --log-file|--add-dir|--output-format) shift 2 ;;
    *) exit 2 ;;
  esac
done
if [ -f expect-credit ]; then
  grep -q '"useG1Credits": true' "$settings" || exit 3
  grep -q '"useG1Credits": true' "$HOME/.gemini/antigravity-cli/settings.json" || exit 4
else
  if grep -q useG1Credits "$settings" "$HOME/.gemini/antigravity-cli/settings.json"; then exit 10; fi
fi
if grep -q secret "$settings" "$HOME/.gemini/antigravity-cli/settings.json"; then exit 5; fi
grep -q 'PreToolUse' "$HOME/.gemini/config/hooks.json" || exit 6
grep -q 'exit 2' "$HOME/.gemini/config/hooks.json" || exit 7
grep -q '"toolPermission": "request-review"' "$settings" || exit 8
printf '%s\n' "$print" >> calls
case "$print" in
 /usage) printf '%s' '{"status":"SUCCESS","num_turns":0,"command":{"name":"usage"}}' ;;
 /credits) printf '%s' '{"status":"SUCCESS","num_turns":0,"command":{"name":"credits","data":{"remaining_credits":20000}}}' ;;
 *) exit 9 ;;
esac
"#).unwrap();
        let calls = homes.join("quota-workspace/calls");
        std::fs::create_dir_all(calls.parent().unwrap()).unwrap();
        let expect_credit = calls.with_file_name("expect-credit");
        std::fs::write(&expect_credit, "enabled").unwrap();
        let output = quota_json(|| true).unwrap();
        assert_eq!(output.credits_enabled, Some(true));
        assert!(output.credits_json.unwrap().contains("20000"));
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "/usage\n/credits\n");
        std::fs::remove_file(&expect_credit).unwrap();
        let output = quota_json(|| false).unwrap();
        assert_eq!(output.credits_enabled, None);
        assert_eq!(output.credits_json, None);
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "/usage\n/credits\n/usage\n");
        // Simulate disabling while the second request was in flight.
        std::fs::write(&expect_credit, "enabled").unwrap();
        std::fs::write(&calls, "").unwrap();
        let output = quota_json(|| !std::fs::read_to_string(&calls).unwrap().contains("/credits")).unwrap();
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "/usage\n/credits\n");
        assert_eq!(output.credits_json, None);
        assert_eq!(output.credits_enabled, None);
        assert!(!homes.join(QUOTA_PROBE_RUN_ID).exists());
        assert!(!transcript_store_for(&homes).join(QUOTA_PROBE_RUN_ID).exists());
        assert_eq!(
            std::fs::read_to_string(preference).unwrap(),
            r#"{"useG1Credits":true,"secret":"never-copy"}"#
        );
    }

    #[test]
    fn provisioning_failure_deletes_the_quota_container_and_leaves_no_transcript_store() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host = tmp.path().join("host");
        let keychain = host.join(crate::scoped_home::LOGIN_KEYCHAIN_LEAF);
        std::fs::create_dir_all(keychain.parent().unwrap()).unwrap();
        std::fs::write(&keychain, "dummy").unwrap();
        let _home = crate::test_support::home_override(&host);
        let homes = tmp.path().join("homes");
        std::fs::create_dir_all(&homes).unwrap();
        let missing = tmp.path().join("agy-not-installed");
        let _env = EnvGuard::set_with_lock(
            &[
                (AGY_HOMES_ROOT_ENV, homes.to_str().unwrap()),
                (AGY_SKIP_POSTURE_ASSERT_ENV, "1"),
                (AGY_SKIP_BINARY_ASSERT_ENV, "0"),
                (AGY_BIN_ENV, missing.to_str().unwrap()),
            ],
            None,
        )
        .with_transcript_store(&transcript_store_for(&homes));
        assert!(usage_json().is_err());
        let (container, transcripts) = leftover_probe_paths(&homes);
        assert!(
            !container.exists(),
            "partial quota container leaked: {}",
            container.display()
        );
        assert!(
            !transcripts.exists(),
            "failed quota probe left a transcript-store entry: {}",
            transcripts.display()
        );
    }

    #[test]
    fn another_process_holding_the_probe_lock_prevents_reclaim() {
        use std::io::{BufRead, Write};

        let tmp = tempfile::TempDir::new().unwrap();
        let homes = tmp.path().join("homes");
        let _env = super::super::test_environment::env_for_provision(&homes);
        let container = homes.join(QUOTA_PROBE_RUN_ID);
        std::fs::create_dir_all(&container).unwrap();
        let marker = container.join("marker");
        std::fs::write(&marker, "active probe").unwrap();
        let mut holder = Command::new("python3")
            .args([
                "-c",
                "import fcntl, sys; f = open(sys.argv[1], 'a'); fcntl.flock(f, fcntl.LOCK_EX); print('locked', flush=True); sys.stdin.readline()",
            ])
            .arg(homes.join("quota-probe.lock"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        std::io::BufReader::new(holder.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        let result = usage_json();
        // Release and reap the subprocess before asserting so failures leave no lock holder.
        holder.stdin.take().unwrap().write_all(b"release\n").unwrap();
        assert!(holder.wait().unwrap().success());
        assert_eq!(ready.trim(), "locked");
        assert_eq!(result.unwrap_err().to_string(), "agy quota check already running");
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "active probe");
        let lock = std::fs::File::open(homes.join("quota-probe.lock")).unwrap();
        lock.try_lock().unwrap();
    }

    #[test]
    fn stale_quota_probe_container_is_removed_before_provision() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host = tmp.path().join("host");
        let keychain = host.join(crate::scoped_home::LOGIN_KEYCHAIN_LEAF);
        std::fs::create_dir_all(keychain.parent().unwrap()).unwrap();
        std::fs::write(&keychain, "dummy").unwrap();
        let _home = crate::test_support::home_override(&host);
        let homes = tmp.path().join("homes");
        let _env = env_for_provision_with_home_override(&homes);
        std::fs::create_dir_all(homes.join("bin")).unwrap();
        crate::hook_guards::write_executable(
            &homes.join("bin/agy"),
            r#"#!/bin/sh
printf '%s' '{"status":"SUCCESS","num_turns":0}'
"#,
        )
        .unwrap();
        let stale = homes.join(QUOTA_PROBE_RUN_ID);
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("marker"), "old").unwrap();
        assert_eq!(usage_json().unwrap(), r#"{"status":"SUCCESS","num_turns":0}"#);
        assert!(!stale.exists(), "canonical stale quota container leaked");
        let (container, transcripts) = leftover_probe_paths(&homes);
        assert!(!container.exists(), "quota container must be deleted after the probe");
        assert!(
            !transcripts.exists(),
            "quota probe must not leave a transcript-store entry"
        );
    }
}
