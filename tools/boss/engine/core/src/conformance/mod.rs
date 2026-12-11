//! Reference-driver conformance harness (design §Migration shape).
//!
//! Golden + cross-transport tests that gate acceptance of every agent-driver
//! extraction. Five surfaces:
//!
//! 1. **Byte-for-byte goldens** — Claude's spawn line, settings.json,
//!    CLAUDE.md, and deny rules (`claude_goldens`), Grok's pane spawn
//!    command (`grok_goldens`), Antigravity's session-settings posture
//!    plus published 1.5.5 samples and synthetic regression timelines (`agy_goldens`),
//!    and Kiro's pane spawn command, mediated profile, native-dialect
//!    acceptance fixtures, and zero default allocation (`kiro_goldens`), all produced *through the
//!    driver interface* (or a pure builder the real driver method delegates
//!    to) — never by reaching past the trait into driver-only helpers.
//! 2. **Ingress equivalence** — stdout-JSONL (Codex) and hook ingress
//!    (Claude, Grok, agy) produce the same [`WorkerEvent`] sequence shape for an
//!    equivalent session. agy's dialect has no `UserPromptSubmit` hook and
//!    `PostToolUse` carries no command output; those gaps are pinned, not
//!    filled in.
//! 3. **Boundary equivalence** — (a) every transport produces equal `TurnEnd`
//!    via `turn_boundary`; (b) the decoded `WorkerEvent` sequence drives the
//!    live-worker activity machine to Idle. See `boundary_equivalence`.
//! 4. **Version pinning** — fixtures and the installed Codex CLI must match
//!    the pinned Codex version; Codex's `--json` stream has no schema version
//!    of its own, so this harness is the only defence against silent drift.
//!    Live `codex --version` is soft-skip without the binary (or on any
//!    live-check failure); set `BOSS_REQUIRE_CODEX_CLI=1` to require it
//!    instead. Grok carries no version pin — the CLI auto-updates itself and
//!    a hard pin turned every automatic bump into a fail-closed provisioning
//!    outage (the observed `grokVersion` is now only logged on drift, never
//!    gated; see `grok::home::assert_inspect_json_posture`). The harness
//!    still pins two version-independent live-CLI surfaces for Grok: the
//!    hidden `--trust` flag still parses, and `grok models` still matches the
//!    pinned descriptor's single-SKU menu; set `BOSS_REQUIRE_GROK_CLI=1` to
//!    require the binary instead of soft-skipping — see `version_pin`.
//!    agy is pinned at **1.5.7 or later** (`MIN_QUALIFIED_AGY_VERSION`).
//!    Live `agy --version` soft-skips when the binary is absent; set
//!    `BOSS_REQUIRE_AGY_CLI=1` to require it. CI cannot authenticate `agy`,
//!    so that live check is meaningful only on a signed-in developer machine;
//!    fixture-side pins carry the contract everywhere else. Authenticated
//!    probes (rules discovery) are the non-test `agy_rules_probe` binary,
//!    not tests under the mandatory sandbox.
//!    Kiro is pinned to a compatibility floor of `kiro-cli >= 3.8.2` / `KAS >= 0.66.145`
//!    on the same major version (`ADMITTED_KIRO_CLI_VERSION` / `ADMITTED_KAS_VERSION`).
//!    Live `kiro-cli --version` soft-skips when the binary is absent or reports
//!    an incompatible version; set `BOSS_REQUIRE_KIRO_CLI=1` to require a
//!    compatible version. The host binary is not hermetically supplied under Bazel.
//!    Claude Code is pinned for lean-environment flag acceptance at
//!    `MIN_QUALIFIED_CLAUDE_LEAN_VERSION` (`2.1.332`). Live checks soft-skip
//!    when `claude` is absent unless `BOSS_REQUIRE_CLAUDE_CLI=1` is set (also
//!    exercised under Bazel by the opt-in `claude_cli_flags_live_test` twin).
//! 5. **Native-dialect transcript normalize** — every registry slug has a
//!    fixture in that driver's on-disk dialect, and normalizing it surfaces a
//!    `[blocked]` marker. Fails closed when a driver is registered without a
//!    fixture (the all-drivers completion test only exercises the post-normalize
//!    canonical shape).
//! 6. **Codex `PreToolUse` guard conformance** — for every model Codex can
//!    dispatch, a fixed live probe exercises the tool-surface routes known to
//!    matter (a plain shell command, a push attempt, `apply_patch`, the
//!    `exec_command`/`write_stdin` bypass, an MCP app tool) against the exact
//!    production guard set, and asserts the observed `(tool_name,
//!    tool_input` key set`, decision)` shape against a checked-in fixture. A
//!    mismatch fails the build — it means Codex's tool surface (or Boss's
//!    guard wiring) drifted from what the fixture recorded. Soft-skip without
//!    a live credential; see `guard_conformance`.
//!
//! Tolerance policy (Codex stream): tolerate additive fields and unknown enum
//! variants (forward-compatible). Fail loudly on removals and on semantic
//! changes to existing fields (item-id base, `error` meaning, required flags).

#![cfg(test)]

mod agy_goldens;
mod anthropic_loopback;
mod bg_coordinator_adversarial;
mod boundary_equivalence;
mod claude_goldens;
mod fixtures;
mod grok_goldens;
mod guard_conformance;
mod ingress_equivalence;
mod kiro_goldens;
mod native_transcript;
mod version_pin;

/// Truthy-env-var parsing shared by every driver's "require the live CLI"
/// gate (`BOSS_REQUIRE_CODEX_CLI`, `BOSS_REQUIRE_GROK_CLI`, `BOSS_REQUIRE_AGY_CLI`,
/// `BOSS_REQUIRE_KIRO_CLI`),
/// so a new driver's pin does not add yet another copy of the same parsing.
fn truthy_env(var: &str) -> bool {
    match std::env::var(var) {
        Ok(v) => {
            let v = v.trim();
            !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
        }
        Err(_) => false,
    }
}

/// Bazel-supplied pinned Codex release binary (`engine_lib_test`'s
/// `BOSS_TEST_CODEX`, the same channel the driver's
/// `config_compatibility_tests` use). The hermetic test wrapper strips
/// `PATH`, so without this channel every live Codex pin below would
/// soft-skip under `bazel test` and the pin would only ever be exercised on
/// a dev shell that happened to have the right `codex` installed.
const BOSS_TEST_CODEX_ENV: &str = "BOSS_TEST_CODEX";

/// Whether the live Codex pins must run (a skip is a failure). True when
/// `BOSS_REQUIRE_CODEX_CLI` is truthy and, always, when Bazel supplies a
/// nonempty `BOSS_TEST_CODEX` path — a checksum-pinned release that is present
/// but silently skipped would defeat the pin.
fn require_codex_cli() -> bool {
    truthy_env("BOSS_REQUIRE_CODEX_CLI") || std::env::var_os(BOSS_TEST_CODEX_ENV).is_some_and(|v| !v.is_empty())
}

/// Resolve the Codex CLI the live pins exercise: the Bazel-supplied pinned
/// release (`BOSS_TEST_CODEX`, canonicalised so the runfiles-relative path
/// survives a `current_dir` change) first, else whatever `codex` is on
/// `PATH`. `None` is the caller's soft-skip case — never reached under Bazel,
/// where the variable is always set.
fn codex_cli_binary() -> Option<std::path::PathBuf> {
    if let Some(raw) = std::env::var_os(BOSS_TEST_CODEX_ENV).filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(raw);
        return Some(path.canonicalize().unwrap_or(path));
    }
    which("codex")
}

fn require_grok_cli() -> bool {
    truthy_env("BOSS_REQUIRE_GROK_CLI") || std::env::var_os("BOSS_GROK_BIN").is_some_and(|v| !v.is_empty())
}

fn require_agy_cli() -> bool {
    truthy_env("BOSS_REQUIRE_AGY_CLI")
}

fn require_kiro_cli() -> bool {
    truthy_env("BOSS_REQUIRE_KIRO_CLI")
}

/// Optional explicit Claude binary override for live conformance pins (used by
/// the opt-in `claude_cli_flags_live_test` twin under Bazel).
const BOSS_CLAUDE_BIN_ENV: &str = "BOSS_CLAUDE_BIN";

fn require_claude_cli() -> bool {
    truthy_env("BOSS_REQUIRE_CLAUDE_CLI") || std::env::var_os(BOSS_CLAUDE_BIN_ENV).is_some_and(|v| !v.is_empty())
}

/// Resolve the Claude CLI the live flag pin exercises: `BOSS_CLAUDE_BIN` first
/// (canonicalised so runfiles-relative paths survive a `current_dir` change),
/// else `claude` on `PATH`. `None` is the caller's soft-skip case when no
/// Claude binary is declared or installed.
fn claude_cli_binary() -> Option<std::path::PathBuf> {
    if let Some(raw) = std::env::var_os(BOSS_CLAUDE_BIN_ENV).filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(raw);
        return Some(path.canonicalize().unwrap_or(path));
    }
    which("claude")
}

/// Explicit binary supplied by the opt-in Grok live conformance twin.
fn grok_cli_binary() -> Option<std::path::PathBuf> {
    if let Some(raw) = std::env::var_os("BOSS_GROK_BIN").filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(raw);
        return Some(path.canonicalize().unwrap_or(path));
    }
    which("grok")
}

/// Resolve the agy CLI the live pin exercises: `BOSS_AGY_BIN` first (the
/// production selector, also used by `agy_rules_probe`), else `agy` on
/// `PATH`. `None` is the caller's soft-skip case. CI images have neither a
/// signed-in account nor, usually, the binary; fixture-side pins still
/// defend the hook contract.
fn agy_cli_binary() -> Option<std::path::PathBuf> {
    if let Some(raw) = std::env::var_os(crate::driver::agy::AGY_BIN_ENV).filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(raw);
        return Some(path.canonicalize().unwrap_or(path));
    }
    which(crate::driver::AgentDriver::descriptor(&crate::driver::AgyDriver::default()).binary)
}

/// Resolve the Kiro CLI the live pin exercises: `BOSS_KIRO_BIN` first, else
/// `kiro-cli` on `PATH`. `None` is the caller's soft-skip case. Fixture-side
/// pins still defend the `>= 3.8.2` / `>= 0.66.145` (same major) floor contract.
fn kiro_cli_binary() -> Option<std::path::PathBuf> {
    if let Some(raw) = std::env::var_os(crate::driver::kiro::KIRO_BIN_ENV).filter(|v| !v.is_empty()) {
        let path = std::path::PathBuf::from(raw);
        return Some(path.canonicalize().unwrap_or(path));
    }
    which(crate::driver::AgentDriver::descriptor(&crate::driver::KiroDriver::default()).binary)
}

/// Resolve `bin` on `PATH` via `which`, same lookup every live-CLI pin needs
/// before it can spawn the binary directly (rather than trusting ambient
/// `PATH` resolution at spawn time). `None` when `which` fails or the binary
/// is absent — never an error, since "not installed" is the caller's normal
/// soft-skip case.
fn which(bin: &str) -> Option<std::path::PathBuf> {
    let out = std::process::Command::new("which").arg(bin).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if path.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(path))
    }
}
