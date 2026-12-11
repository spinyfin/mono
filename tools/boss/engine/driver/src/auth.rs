//! Typed per-driver authentication failure detection, sign-in instructions,
//! and active credential checks.
//!
//! Every [`crate::AgentDriver`] supplies its own sign-in instructions at
//! compile time, classifies its own auth errors, and runs its own real,
//! non-interactive credential check. Never store, log, or display raw
//! credentials or tokens.

use std::fs;
use std::path::Path;
use std::time::Duration;

use boss_codex_auth::{CodexAuthError, adopt_refresh_if_newer, snapshot_auth_into_codex_home};
use boss_engine_codex_hook_trust::{AppServer, AppServerError, ClientInfo};
use boss_engine_live_status_redact::redact_text;
use boss_engine_utils::string_clip::clip_to_bytes;
use serde::{Deserialize, Serialize};

use crate::AgentDriver;
use crate::agy::environment::AgyProcessEnvironment;
use crate::agy::home::{AgyModelsProbeOutcome, probe_agy_models_outcome};
use crate::bounded_command::run_bounded_as;
use crate::grok::oauth_refresh::GrokOauthLiveness;
use crate::kiro::classify_error::{KiroPreflightError, KiroPreflightFailureKind};
use crate::kiro::environment::{KiroProcessEnvironment, verify_authenticated_preflight};
use crate::kiro::home::{provision_credential_bridge, validate_credential_bridge};
use crate::provider_limit::contains_any;

/// Maximum byte length of a sanitized authentication failure reason.
const AUTH_REASON_MAX_BYTES: usize = 256;

/// Default wall-clock budget for active per-driver authentication checks.
pub const DEFAULT_AUTH_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Actionable sign-in instructions owned by each [`crate::AgentDriver`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverSignInInstructions {
    /// Exact command the user runs to sign in (e.g. `claude`, `codex login`,
    /// `grok login`, `kiro-cli login`, `agy`).
    pub command: String,
    /// Human description of where to run `command`.
    pub where_to_run: String,
    /// Ordered, step-by-step instructions to complete sign-in.
    pub steps: Vec<String>,
    /// Whether an interactive terminal can launch `command` directly.
    pub supports_interactive_terminal_launch: bool,
}

/// Typed per-driver authentication failure carrying the driver slug and a
/// sanitized, credential-free reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverAuthFailure {
    /// Driver slug (e.g. `"agy"`, `"claude"`, `"codex"`, `"grok"`, `"kiro"`).
    pub driver: String,
    /// Bounded, credential-free explanation of the authentication failure.
    pub reason: String,
}

impl DriverAuthFailure {
    /// Build a typed auth failure with a sanitized, credential-free reason.
    pub fn new(driver: impl Into<String>, raw_reason: &str) -> Self {
        Self {
            driver: driver.into(),
            reason: sanitize_auth_reason(raw_reason),
        }
    }
}

impl std::fmt::Display for DriverAuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} authentication failed: {}", self.driver, self.reason)
    }
}

impl std::error::Error for DriverAuthFailure {}

/// Result of running a driver's real, non-interactive credential check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriverAuthCheckOutcome {
    /// The driver's own credential check confirmed an active authenticated session.
    Authenticated,
    /// The driver's own credential check confirmed missing, expired, or rejected credentials.
    Unauthenticated(DriverAuthFailure),
    /// The check could not determine authentication state (e.g. binary missing,
    /// transient network/timeout error, or non-auth failure). Callers must NOT
    /// treat this as authenticated or clear an active auth failure.
    Inconclusive(String),
}

/// Single engine-wide detector entry point: classify raw error/log text for
/// `driver_slug` through that driver's own [`crate::AgentDriver::classify_auth_failure`]
/// implementation (including guard-only drivers such as `kiro`).
pub fn classify_driver_auth_failure(driver_slug: &str, raw_output: &str) -> Option<DriverAuthFailure> {
    let driver = crate::DriverRegistry::shared().get_for_auth(driver_slug)?;
    driver.classify_auth_failure(raw_output)
}

/// Sanitize and bound a raw authentication error string so no credentials,
/// tokens, API keys, or multi-line log dumps are ever stored or displayed.
pub fn sanitize_auth_reason(raw: &str) -> String {
    let redacted = redact_text(raw);
    let scrubbed = scrub_residual_secret_tokens(&redacted);
    let single_line = scrubbed.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped = clip_to_bytes(single_line.trim(), AUTH_REASON_MAX_BYTES);
    if clipped.is_empty() {
        "authentication credentials missing or rejected".to_owned()
    } else {
        clipped
    }
}

/// Extra defense-in-depth scrubbing for token shapes that may appear bare in
/// provider error messages (JWTs, Bearer headers, vendor key prefixes).
fn scrub_residual_secret_tokens(input: &str) -> String {
    let mut out = Vec::new();
    let mut redact_next = false;
    for token in input.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if redact_next {
            out.push("[REDACTED]");
            redact_next = false;
            continue;
        }
        if lower == "bearer" || lower == "authorization:" {
            out.push(token);
            redact_next = true;
            continue;
        }
        let cleaned = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']'));
        let looks_like_secret = cleaned.starts_with("sk-")
            || cleaned.starts_with("xai-")
            || cleaned.starts_with("ya29.")
            || cleaned.starts_with("AIza")
            || cleaned.starts_with("gho_")
            || cleaned.starts_with("ghp_")
            || cleaned.starts_with("ghu_")
            || (cleaned.starts_with("eyJ") && cleaned.matches('.').count() >= 2 && cleaned.len() >= 24);
        if looks_like_secret {
            out.push("[REDACTED]");
        } else {
            out.push(token);
        }
    }
    out.join(" ")
}

/// Shared line-level matcher for driver-owned auth marker tables.
///
/// Requires an explicit provider-specific marker match — never matches bare
/// `401` status tokens or generic prose.
pub(crate) fn match_auth_failure(driver: &str, raw_output: &str, markers: &[&str]) -> Option<DriverAuthFailure> {
    let trimmed = raw_output.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if !contains_any(&lower, markers) {
        return None;
    }
    let line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| contains_any(&line.to_ascii_lowercase(), markers))
        .unwrap_or(trimmed);
    Some(DriverAuthFailure::new(driver, line))
}

// ---------------------------------------------------------------------------
// Per-driver real credential checks
// ---------------------------------------------------------------------------

/// Claude Code authentication error vocabulary.
pub(crate) const CLAUDE_AUTH_MARKERS: &[&str] = &[
    "api error: 401",
    "authentication_error",
    "authentication_failed",
    "invalid api key",
    "invalid_api_key",
    "invalid x-api-key",
    "could not resolve authentication",
    "oauth token has expired",
    "oauth token expired",
    "error: not logged in",
    "please run /login",
    "run /login",
];

/// Claude auth check: reuses `boss_engine_driver_quota::probes::claude::usage_command`
/// (`claude -p /usage --output-format json` with `CLAUDE_UNSET_ENV_VARS` removed).
pub(crate) fn check_claude_auth(program: &Path, timeout: Duration) -> DriverAuthCheckOutcome {
    let mut command = boss_engine_driver_quota::probes::claude::usage_command(program);
    let output = match run_bounded_as(&mut command, timeout, "claude auth check failed") {
        Ok(output) => output,
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not run `claude -p /usage`: {err:#}"
            )));
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stderr}\n{stdout}");

    if !output.status.success() {
        if let Some(failure) = crate::ClaudeDriver.classify_auth_failure(&combined) {
            return DriverAuthCheckOutcome::Unauthenticated(failure);
        }
        let detail = stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("exited non-zero without output");
        return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
            "`claude -p /usage` exited non-zero: {detail}"
        )));
    }

    match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(value) => {
            let result_text = value.get("result").and_then(serde_json::Value::as_str).unwrap_or("");
            if let Some(failure) = crate::ClaudeDriver.classify_auth_failure(result_text) {
                return DriverAuthCheckOutcome::Unauthenticated(failure);
            }
            let lower = result_text.to_ascii_lowercase();
            if lower.contains("not logged in") || lower.contains("/login") {
                return DriverAuthCheckOutcome::Unauthenticated(DriverAuthFailure::new("claude", result_text));
            }
            if !result_text.trim().is_empty() && boss_engine_driver_quota::parse::claude_usage_authenticated(&stdout) {
                DriverAuthCheckOutcome::Authenticated
            } else {
                DriverAuthCheckOutcome::Inconclusive(
                    "`claude -p /usage --output-format json` did not confirm an authenticated usage result".to_owned(),
                )
            }
        }
        Err(_) => {
            if let Some(failure) = crate::ClaudeDriver.classify_auth_failure(&combined) {
                return DriverAuthCheckOutcome::Unauthenticated(failure);
            }
            DriverAuthCheckOutcome::Inconclusive(
                "`claude -p /usage --output-format json` returned non-JSON output".to_owned(),
            )
        }
    }
}

/// Codex auth check: `boss_codex_auth` `auth.json` validation + isolated
/// `codex app-server` `account/rateLimits/read`.
pub(crate) fn check_codex_auth(program: &Path, source_auth: &Path, timeout: Duration) -> DriverAuthCheckOutcome {
    let scratch = match tempfile::Builder::new().prefix("boss-codex-auth-check-").tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not create scratch CODEX_HOME: {err}"
            )));
        }
    };
    let snapshot = match snapshot_auth_into_codex_home(source_auth, scratch.path()) {
        Ok(snapshot) => snapshot,
        Err(
            err @ (CodexAuthError::SourceMissing { .. }
            | CodexAuthError::SourceIsSymlink { .. }
            | CodexAuthError::SourceNotRegularFile { .. }
            | CodexAuthError::InvalidAuthShape { .. }),
        ) => {
            return DriverAuthCheckOutcome::Unauthenticated(DriverAuthFailure::new("codex", &err.to_string()));
        }
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&err.to_string()));
        }
    };

    let server = AppServer {
        program: program.to_path_buf(),
        extra_env: vec![("CODEX_HOME".to_owned(), scratch.path().display().to_string())],
        cwd: None,
        client_info: ClientInfo {
            name: "boss-auth-check".into(),
            title: Some("Boss auth check".into()),
            version: "1.0.0".into(),
        },
        timeout,
    };
    let result = boss_engine_driver_quota::probes::codex::read_rate_limits(&server);

    let _ = adopt_refresh_if_newer(&snapshot, scratch.path());

    match result {
        Ok(_) => DriverAuthCheckOutcome::Authenticated,
        Err(AppServerError::NotFound { program }) => DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(
            &format!("`{}` is not installed or not on PATH", program.display()),
        )),
        Err(err) => {
            let text = err.to_string();
            if let Some(failure) = crate::CodexDriver::default().classify_auth_failure(&text) {
                DriverAuthCheckOutcome::Unauthenticated(failure)
            } else {
                DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&text))
            }
        }
    }
}

/// Agy auth check: validate login-keychain bridge and run the shared
/// `agy/home.rs::probe_agy_models_outcome` probe under [`AgyProcessEnvironment`].
pub(crate) fn check_agy_auth(program: &Path, login_keychain: Option<&Path>) -> DriverAuthCheckOutcome {
    let scratch = match tempfile::Builder::new().prefix("boss-agy-auth-check-").tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not create scratch home for agy auth check: {err}"
            )));
        }
    };
    let process_home = scratch.path().join("process-home");
    let control_dir = scratch.path().join("control");
    if let Err(err) =
        fs::create_dir_all(process_home.join(".gemini/antigravity-cli")).and_then(|()| fs::create_dir_all(&control_dir))
    {
        return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
            "could not create agy auth check directories: {err}"
        )));
    }
    let env = match AgyProcessEnvironment::resolve(
        &process_home,
        &control_dir.join("agy.log"),
        &control_dir.join("settings.json"),
        program.to_path_buf(),
    ) {
        Ok(env) => env,
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not resolve agy process environment: {err:#}"
            )));
        }
    };
    let env = env.with_login_keychain(login_keychain);
    if let Err(err) = env.provision_home_delegates().and_then(|()| env.seed_credentials()) {
        let text = format!("{err:#}");
        return match crate::AgyDriver::default().classify_auth_failure(&text) {
            Some(failure) => DriverAuthCheckOutcome::Unauthenticated(failure),
            None => DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&text)),
        };
    }
    match probe_agy_models_outcome(&env) {
        AgyModelsProbeOutcome::Authenticated => DriverAuthCheckOutcome::Authenticated,
        AgyModelsProbeOutcome::Unauthenticated(failure) => DriverAuthCheckOutcome::Unauthenticated(failure),
        AgyModelsProbeOutcome::ExecutionFailure { message, .. } => {
            DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&message))
        }
    }
}

/// Grok auth check: `grok/oauth_refresh.rs` `grok models` affirmation under
/// the OAuth-only environment belt.
pub(crate) fn check_grok_auth(program: &Path, auth_path: &Path, timeout: Duration) -> DriverAuthCheckOutcome {
    match crate::grok::oauth_refresh::refresh_with_program(program, auth_path, timeout) {
        Ok(GrokOauthLiveness::LoggedIn) => DriverAuthCheckOutcome::Authenticated,
        Ok(GrokOauthLiveness::NotLoggedIn { detail }) => {
            DriverAuthCheckOutcome::Unauthenticated(DriverAuthFailure::new("grok", &detail))
        }
        Err(err) => {
            let text = format!("{err:#}");
            if let Some(failure) = crate::GrokDriver::default().classify_auth_failure(&text) {
                DriverAuthCheckOutcome::Unauthenticated(failure)
            } else {
                DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&text))
            }
        }
    }
}

/// Kiro auth check: `kiro/home.rs` credential bridge validation +
/// `kiro/environment.rs::verify_authenticated_preflight` under [`KiroProcessEnvironment`].
pub(crate) fn check_kiro_auth(program: &Path, auth_source: Option<&Path>) -> DriverAuthCheckOutcome {
    let scratch = match tempfile::Builder::new().prefix("boss-kiro-auth-check-").tempdir() {
        Ok(dir) => dir,
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not create scratch home for kiro auth check: {err}"
            )));
        }
    };
    let process_home = scratch.path().join("process-home");
    let kiro_home = scratch.path().join("kiro-home");
    let runtime_dir = scratch.path().join("runtime");
    let dump_dir = scratch.path().join("dump");
    let tmp_dir = scratch.path().join("tmp");
    for dir in [&process_home, &kiro_home, &runtime_dir, &dump_dir, &tmp_dir] {
        if let Err(err) = fs::create_dir_all(dir) {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not create kiro auth check directories: {err}"
            )));
        }
    }
    if let Err(err) = provision_credential_bridge(&process_home, auth_source) {
        return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
            "could not provision kiro credential bridge: {err:#}"
        )));
    }
    if let Err(preflight) = validate_credential_bridge(&process_home, auth_source) {
        return DriverAuthCheckOutcome::Unauthenticated(DriverAuthFailure::new("kiro", &preflight.message));
    }

    let env = match KiroProcessEnvironment::resolve(
        &process_home,
        &kiro_home,
        &runtime_dir,
        &dump_dir,
        &tmp_dir,
        program.to_path_buf(),
    ) {
        Ok(env) => env,
        Err(err) => {
            return DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!(
                "could not resolve kiro process environment: {err:#}"
            )));
        }
    };
    match verify_authenticated_preflight(&env) {
        Ok(()) => DriverAuthCheckOutcome::Authenticated,
        Err(err) => {
            if let Some(preflight) = err.downcast_ref::<KiroPreflightError>()
                && preflight.kind == KiroPreflightFailureKind::LoginMissingOrExpired
            {
                return DriverAuthCheckOutcome::Unauthenticated(DriverAuthFailure::new("kiro", &preflight.message));
            }
            DriverAuthCheckOutcome::Inconclusive(sanitize_auth_reason(&format!("{err:#}")))
        }
    }
}

pub(crate) fn claude_sign_in_instructions() -> crate::DriverSignInInstructions {
    crate::DriverSignInInstructions {
        command: "claude".to_owned(),
        where_to_run: "an interactive terminal on this Mac".to_owned(),
        steps: vec![
            "Run `claude` in an interactive terminal on this Mac (with `ANTHROPIC_API_KEY` unset).".to_owned(),
            "Complete the sign-in flow when prompted (or run `/login` inside Claude Code).".to_owned(),
            "Confirm sign-in succeeds, then exit Claude Code.".to_owned(),
        ],
        supports_interactive_terminal_launch: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentDriver, AgyDriver, ClaudeDriver, CodexDriver, DriverRegistry, GrokDriver, KiroDriver};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn write_stub_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn registry_exposes_all_drivers_for_auth_with_exact_sign_in_commands() {
        let registry = DriverRegistry::default();
        assert_eq!(
            registry.all_slugs_for_auth(),
            vec!["agy", "agy-3p", "claude", "codex", "grok", "kiro"]
        );
        let expected = [
            ("agy", "agy"),
            ("agy-3p", "agy"),
            ("claude", "claude"),
            ("codex", "codex login"),
            ("grok", "grok login"),
            ("kiro", "kiro-cli login"),
        ];
        for (slug, command) in expected {
            let driver = registry.require_for_auth(slug).expect("driver registered for auth");
            let instructions = driver.sign_in_instructions();
            assert_eq!(instructions.command, command, "driver {slug}");
            assert!(!instructions.where_to_run.trim().is_empty(), "driver {slug}");
            assert!(!instructions.steps.is_empty(), "driver {slug}");
            assert!(instructions.supports_interactive_terminal_launch, "driver {slug}");
        }
    }

    #[test]
    fn sanitize_auth_reason_never_leaks_credentials_or_tokens() {
        let raw = "401 Unauthorized: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature123 sk-ant-secret-key-9999 xai-secret-token-1234";
        let sanitized = sanitize_auth_reason(raw);
        assert!(!sanitized.contains("eyJhbGciOi"), "{sanitized}");
        assert!(!sanitized.contains("sk-ant-secret"), "{sanitized}");
        assert!(!sanitized.contains("xai-secret-token"), "{sanitized}");
        assert!(sanitized.contains("401"), "{sanitized}");
    }

    #[test]
    fn per_driver_classify_auth_failure_detects_real_errors_and_ignores_non_auth() {
        // agy
        let agy_fail = AgyDriver::default()
            .classify_auth_failure(
                "agy credentials missing or invalid in worker home: login keychain bridge is missing or is not a symlink",
            )
            .expect("agy auth failure");
        assert_eq!(agy_fail.driver, "agy");
        assert!(
            AgyDriver::default()
                .classify_auth_failure("QUOTA_EXHAUSTED: You have exhausted your quota on this model.")
                .is_none()
        );

        // claude
        let claude_fail = ClaudeDriver
            .classify_auth_failure("API Error: 401 authentication_error: OAuth token has expired")
            .expect("claude auth failure");
        assert_eq!(claude_fail.driver, "claude");
        assert!(
            ClaudeDriver
                .classify_auth_failure("API Error: 529 overloaded_error")
                .is_none()
        );

        // codex
        let codex_fail = CodexDriver::default()
            .classify_auth_failure("codex auth source not found at /Users/test/.codex/auth.json")
            .expect("codex auth failure");
        assert_eq!(codex_fail.driver, "codex");
        assert!(
            CodexDriver::default()
                .classify_auth_failure("503 service unavailable")
                .is_none()
        );

        // grok
        let grok_fail = GrokDriver::default()
            .classify_auth_failure(
                "Grok worker preflight failed: Grok OAuth is unavailable; `grok models` did not affirm a grok.com login.",
            )
            .expect("grok auth failure");
        assert_eq!(grok_fail.driver, "grok");
        assert!(GrokDriver::default().classify_auth_failure("502 bad gateway").is_none());

        // kiro (including false-positive social-login line guard)
        let kiro_fail = KiroDriver::default()
            .classify_auth_failure("kiro admission refused (login_missing_or_expired): you are not logged in")
            .expect("kiro auth failure");
        assert_eq!(kiro_fail.driver, "kiro");
        assert!(
            KiroDriver::default()
                .classify_auth_failure(crate::kiro::classify_error::FALSE_POSITIVE_BUILDER_TOKEN_LOG)
                .is_none(),
            "benign social-login log line must never trigger an auth failure"
        );
    }

    #[test]
    fn check_claude_auth_unsets_api_key_and_classifies_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let ok_stub = write_stub_script(
            dir.path(),
            "claude-ok",
            r#"
if [ -n "${ANTHROPIC_API_KEY+x}" ]; then
  echo "ANTHROPIC_API_KEY leaked" >&2
  exit 2
fi
printf '{"is_error":false,"result":"Current session: 10%% used"}\n'
"#,
        );
        let unauth_stub = write_stub_script(
            dir.path(),
            "claude-unauth",
            r#"echo "Error: Not logged in · Please run /login" >&2; exit 1"#,
        );
        let signed_out = write_stub_script(
            dir.path(),
            "claude-signed-out",
            r#"printf '{"is_error":false,"result":"Not logged in"}\n'"#,
        );
        assert!(matches!(
            check_claude_auth(&signed_out, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Unauthenticated(_)
        ));
        let inconclusive_stub =
            write_stub_script(dir.path(), "claude-net", r#"echo "connection timed out" >&2; exit 1"#);

        assert_eq!(
            check_claude_auth(&ok_stub, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Authenticated
        );
        assert!(matches!(
            check_claude_auth(&unauth_stub, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "claude"
        ));
        assert!(matches!(
            check_claude_auth(&inconclusive_stub, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Inconclusive(_)
        ));
    }

    #[test]
    fn check_codex_auth_validates_auth_json_and_probes_app_server() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-auth.json");
        let stub = write_stub_script(
            dir.path(),
            "codex-ok",
            r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"userAgent":"codex-stub"}}\n'
      ;;
    *'"method":"account/rateLimits/read"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"rateLimits":{}}}\n'
      exit 0
      ;;
  esac
done
"#,
        );
        assert!(matches!(
            check_codex_auth(&stub, &missing, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "codex"
        ));

        let valid_auth = dir.path().join("auth.json");
        fs::write(
            &valid_auth,
            r#"{"tokens":{"access_token":"tok","refresh_token":"ref"}}"#,
        )
        .unwrap();
        assert_eq!(
            check_codex_auth(&stub, &valid_auth, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Authenticated
        );

        let unauth_stub = write_stub_script(
            dir.path(),
            "codex-unauth",
            r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"userAgent":"codex-stub"}}\n'
      ;;
    *'"method":"account/rateLimits/read"'*)
      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Not authenticated: please run codex login"}}\n'
      exit 0
      ;;
  esac
done
"#,
        );
        assert!(matches!(
            check_codex_auth(&unauth_stub, &valid_auth, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "codex"
        ));
    }

    #[test]
    fn check_agy_auth_validates_keychain_bridge_and_chained_auth_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let _guard =
            crate::agy::test_environment::EnvGuard::set(&[(crate::agy::environment::AGY_SKIP_BINARY_ASSERT_ENV, "1")]);
        let keychain = dir.path().join("login.keychain-db");
        fs::write(&keychain, b"fake-keychain-bytes").unwrap();

        let ok_stub = write_stub_script(
            dir.path(),
            "agy-ok",
            r#"
[ "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}" = "1" ] || exit 2
[ -f "$HOME/.gemini/antigravity-cli/antigravity-oauth-token" ] || {
  echo "Error: Please sign in to view available models." >&2
  exit 1
}
log=""
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--log-file" ]; then
    log="$2"
    shift 2
  else
    shift
  fi
done
echo "ChainedAuth: authenticated via keychain" > "$log"
exit 0
"#,
        );
        let no_evidence_stub = write_stub_script(dir.path(), "agy-no-auth", r#"exit 0"#);
        let crash_stub = write_stub_script(
            dir.path(),
            "agy-crash",
            r#"echo "internal panic: segfault" >&2; exit 1"#,
        );

        assert!(matches!(
            check_agy_auth(&ok_stub, None),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "agy"
        ));
        assert_eq!(
            check_agy_auth(&ok_stub, Some(&keychain)),
            DriverAuthCheckOutcome::Authenticated
        );
        assert!(matches!(
            check_agy_auth(&no_evidence_stub, Some(&keychain)),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "agy"
        ));
        // Unexplained non-zero exit must be Inconclusive, never Unauthenticated.
        assert!(matches!(
            check_agy_auth(&crash_stub, Some(&keychain)),
            DriverAuthCheckOutcome::Inconclusive(_)
        ));
    }

    #[test]
    fn agy_models_probe_detects_documented_signed_out_error() {
        let dir = tempfile::tempdir().unwrap();
        let stub = write_stub_script(
            dir.path(),
            "agy-signed-out",
            r#"echo "Error: Please sign in to view available models." >&2; exit 1"#,
        );
        let env = AgyProcessEnvironment::resolve(
            dir.path(),
            &dir.path().join("agy.log"),
            &dir.path().join("settings.json"),
            stub,
        )
        .unwrap();
        assert!(matches!(
            probe_agy_models_outcome(&env),
            AgyModelsProbeOutcome::Unauthenticated(_)
        ));
    }

    #[test]
    fn agy_classify_ignores_probe_timeouts_and_unexplained_nonzero_exits() {
        let driver = AgyDriver::default();
        assert!(
            driver
                .classify_auth_failure("agy models probe did not complete: command did not complete within 30s")
                .is_none(),
            "probe timeout must never classify as an auth failure"
        );
        assert!(
            driver
                .classify_auth_failure(
                    "agy credentials missing or invalid in worker home: agy models authentication check failed (exit status: 1); see control/agy-models-probe.log"
                )
                .is_none(),
            "unexplained non-zero probe exit must never classify as an auth failure"
        );
        assert!(
            driver
                .classify_auth_failure(
                    "agy credentials missing or invalid in worker home: agy models exited successfully without authentication evidence; see control/agy-models-probe.log"
                )
                .is_some(),
            "exit 0 without ChainedAuth evidence must classify as an auth failure"
        );
    }

    #[test]
    fn codex_classify_ignores_snapshot_io_and_lock_failures() {
        let driver = CodexDriver::default();
        let io_chain = "snapshotting codex auth from /Users/test/.codex/auth.json into /tmp/codex-home: failed to write auth snapshot: Permission denied (os error 13)";
        assert!(
            driver.classify_auth_failure(io_chain).is_none(),
            "destination I/O error wrapped in snapshot context must not classify as auth failure"
        );
        let lock_chain = "snapshotting codex auth from /Users/test/.codex/auth.json into /tmp/codex-home: failed to acquire codex auth lock: Resource temporarily unavailable";
        assert!(
            driver.classify_auth_failure(lock_chain).is_none(),
            "lock failure wrapped in snapshot context must not classify as auth failure"
        );
    }

    #[test]
    fn per_driver_classify_requires_driver_error_vocabulary() {
        let registry = DriverRegistry::default();
        let prose_samples = [
            "the gh API returned 401 Unauthorized when checking PR status",
            "implemented 401 handling for the client",
            "documented codex login and grok login in the README",
            "config failed structural validation on line 12",
            "HTTP 401 from unrelated downstream test server",
        ];
        for slug in registry.all_slugs_for_auth() {
            let driver = registry.require_for_auth(slug).unwrap();
            for sample in prose_samples {
                // Error-shaped text is classified only after the engine has
                // selected a provider error; completion tests guard prose exclusion.
                let expected = (slug == "codex" && sample.contains("401 Unauthorized"))
                    || (slug == "grok" && sample.starts_with("HTTP 401"));
                assert_eq!(
                    driver.classify_auth_failure(sample).is_some(),
                    expected,
                    "driver {slug}: {sample}"
                );
            }
        }
    }

    #[test]
    fn check_grok_auth_uses_grok_models_affirmation() {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        fs::write(&auth, b"{}").unwrap();

        let ok_stub = write_stub_script(dir.path(), "grok-ok", r#"echo "You are logged in with grok.com.""#);
        let unauth_stub = write_stub_script(dir.path(), "grok-unauth", r#"echo "You are not authenticated.""#);

        assert_eq!(
            check_grok_auth(&ok_stub, &auth, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Authenticated
        );
        assert!(matches!(
            check_grok_auth(&unauth_stub, &auth, Duration::from_secs(5)),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "grok"
        ));
    }

    #[test]
    fn check_kiro_auth_validates_credential_bridge_and_whoami_json() {
        let dir = tempfile::tempdir().unwrap();
        let auth_dir = dir.path().join("kiro-cli");
        fs::create_dir_all(&auth_dir).unwrap();
        fs::write(auth_dir.join("data.sqlite3"), b"sqlite-stub").unwrap();

        let ok_stub = write_stub_script(dir.path(), "kiro-ok", r#"printf '{"account":{"id":"acct-1"}}\n'"#);
        let unauth_stub = write_stub_script(
            dir.path(),
            "kiro-unauth",
            r#"echo "You are not logged in. Run kiro-cli login." >&2; exit 1"#,
        );
        let net_stub = write_stub_script(dir.path(), "kiro-net", r#"echo "connection refused" >&2; exit 1"#);

        assert!(matches!(
            check_kiro_auth(&ok_stub, None),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "kiro"
        ));
        assert_eq!(
            check_kiro_auth(&ok_stub, Some(&auth_dir)),
            DriverAuthCheckOutcome::Authenticated
        );
        assert!(matches!(
            check_kiro_auth(&unauth_stub, Some(&auth_dir)),
            DriverAuthCheckOutcome::Unauthenticated(ref f) if f.driver == "kiro"
        ));
        assert!(matches!(
            check_kiro_auth(&net_stub, Some(&auth_dir)),
            DriverAuthCheckOutcome::Inconclusive(_)
        ));
    }

    #[test]
    fn auth_check_binary_resolvers_use_documented_env_vars_and_owned_agy_binary() {
        // Kiro uses BOSS_KIRO_BIN (never BOSS_KIRO_BINARY).
        let dir = tempfile::tempdir().unwrap();
        let kiro_stub = write_stub_script(dir.path(), "kiro-override", "exit 0");
        {
            let _kiro_guard = crate::agy::test_environment::EnvGuard::set(&[(
                crate::kiro::environment::KIRO_BIN_ENV,
                kiro_stub.to_str().unwrap(),
            )]);
            assert_eq!(
                crate::kiro::environment::resolve_kiro_executable().unwrap(),
                fs::canonicalize(&kiro_stub).unwrap()
            );
        }

        // Agy uses an installed Boss-owned binary under homes_root/bin even when
        // PATH has no `agy`, and respects BOSS_AGY_BIN when set.
        let homes_root = dir.path().join("agy-homes");
        let owned_bin = homes_root.join("bin").join("agy");
        fs::create_dir_all(owned_bin.parent().unwrap()).unwrap();
        write_stub_script(owned_bin.parent().unwrap(), "agy", "exit 0");
        {
            let _agy_guard = crate::agy::test_environment::EnvGuard::set(&[
                ("PATH", "/nonexistent-path-for-test"),
                (crate::agy::environment::AGY_BIN_ENV, ""),
                (crate::agy::environment::AGY_SKIP_BINARY_ASSERT_ENV, "1"),
            ]);
            let resolved = crate::agy::environment::resolve_agy_binary(&homes_root).unwrap();
            assert_eq!(resolved, owned_bin);
        }

        let agy_override = write_stub_script(dir.path(), "agy-override", "exit 0");
        let fresh_homes = dir.path().join("agy-homes-override");
        {
            let _agy_guard = crate::agy::test_environment::EnvGuard::set(&[
                ("PATH", "/nonexistent-path-for-test"),
                (crate::agy::environment::AGY_BIN_ENV, agy_override.to_str().unwrap()),
                (crate::agy::environment::AGY_SKIP_BINARY_ASSERT_ENV, "1"),
            ]);
            let resolved = crate::agy::environment::resolve_agy_binary(&fresh_homes).unwrap();
            assert_eq!(resolved, fresh_homes.join("bin").join("agy"));
        }
    }
}
