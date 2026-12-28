//! Grok `--sandbox` / `--allow` / `--deny` / `--permission-mode` rendering
//! (design T-17).
//!
//! Uses the profile names and rule grammar characterised by
//! `tools/boss/docs/investigations/grok-permission-isolation-2026-07-27.md`
//! (T-16): built-in sandbox profiles fail closed on a bad custom-profile
//! config, `deny` globs are kernel-enforced (Seatbelt on macOS) but reject
//! brace-alternation glob syntax at start-time, and `--deny`/`--allow` accept
//! Claude-shaped tool prefixes (`Bash`, `Read`, `Edit`, …) — never Grok's own
//! tool ids (`run_terminal_command` is accepted but inert, a silent fail-open
//! this module must not reproduce).
//!
//! Two independent enforcement layers, both written from here:
//! - **Sandbox**: Grok's custom profile on non-macOS/remote workers. Local
//!   macOS workers run with Grok's sandbox disabled so repository test actions
//!   can apply their own hermetic Seatbelt profile.
//! - **Rule grammar** (`--deny 'Bash(...)'` / `'Read(...)'` / `'Edit(...)'`):
//!   the structural deny set (Boss data dir belt, `rm -rf`, `sudo`,
//!   `bossctl`) — command-pattern denies the sandbox's path-based `deny`
//!   cannot express.
//!
//! These policies complement the `PreToolUse` guards ([`super::hooks`]).
//! Local macOS workers intentionally rely on the repository's test sandbox
//! rather than a Boss-owned OS-level profile.
//!
//! ## Deny-by-default for the restricted kinds
//!
//! The kinds the engine forces to `dontAsk` (answer agent, review guide,
//! progression) must run their allowlist and get a refusal for everything
//! else, with nothing ever waiting on a keypress. In Grok's interactive TUI
//! the `--permission-mode dontAsk` flag does not do that. Measured on grok
//! 1.0.70
//! (`tools/boss/docs/investigations/grok-restricted-permission-mode-in-the-tui-2026-11-18.md`):
//!
//! - The flag puts the session in `default` (ask) mode, with or without
//!   `--always-approve` beside it. A command outside the allowlist then opens
//!   an approval dialog, and an unattended pane sits on it indefinitely.
//! - The posture the flag's name promises is reached through the
//!   Claude-compatible setting `permissions.defaultMode = "dontAsk"`: a call
//!   outside the allowlist is refused at once and the model is told so.
//! - `--always-approve` takes precedence over that setting and runs
//!   everything no `--deny` rule names, unless the flag is also present, in
//!   which case the session is back in ask mode and the setting decides.
//!
//! So a restricted kind is launched without `--always-approve`
//! ([`super::build_grok_pane_command`]), with the setting written into its
//! scoped process `HOME` ([`write_restricted_claude_settings`]), and with the
//! flag kept as the belt that stops a stray `--always-approve` from turning
//! the session into allow-everything.

use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::WorkerKind;

/// True when this host must launch Grok with `--sandbox off` and must not
/// write `$GROK_HOME/sandbox.toml`: local macOS, so repository test actions
/// can apply their own hermetic Seatbelt profile.
pub fn grok_sandbox_disabled(is_remote: bool) -> bool {
    cfg!(target_os = "macos") && !is_remote
}

/// Built-in sandbox profile `[profiles.NAME].extends` must name (never
/// `off`/`none` — investigation §`sandbox.toml` schema). Reviewer extends
/// `read-only` so the custom `sandbox.toml` path (non-macOS / remote) has
/// no-CWD-write. Local macOS Grok uses `--sandbox off` instead, so Reviewer
/// writes and publishing are fenced by the Reviewer PreToolUse guard as well
/// as the CLI rules in [`structural_deny_rules`]. Every other kind needs to
/// write its own workspace.
fn sandbox_base_profile(worker_kind: WorkerKind) -> &'static str {
    match worker_kind {
        // Grok never actually dispatches a review-guide job (it is pinned to
        // Codex's `gpt-6-astra`), but this match must stay total. Read-only
        // is the closest existing posture — strictly narrower than the empty
        // Codex allowlist would allow, never wider.
        WorkerKind::Reviewer | WorkerKind::ReviewGuide | WorkerKind::Progression => "read-only",
        WorkerKind::Standard | WorkerKind::Triage | WorkerKind::AnswerAgent => "workspace",
    }
}

/// Name of the Boss-owned custom profile written to `sandbox.toml`, one per
/// base profile so the two postures never collide in the same file.
fn boss_sandbox_profile_name(worker_kind: WorkerKind) -> &'static str {
    match worker_kind {
        WorkerKind::Reviewer | WorkerKind::ReviewGuide | WorkerKind::Progression => "boss-read-only",
        WorkerKind::Standard | WorkerKind::Triage | WorkerKind::AnswerAgent => "boss-workspace",
    }
}

/// The `--sandbox <profile>` value the spawn flow must apply.
///
/// Remote workers get the bare built-in name: there is no Boss data dir to
/// fence (see [`crate::PermissionInput::is_remote`] doc) and no local
/// `sandbox.toml` gets written for them, so naming a custom profile that was
/// never materialised would refuse the worker to start (fail-closed on an
/// unresolvable `extends`/profile name is the documented behaviour — exactly
/// the property we want for a genuinely bad config, but not what we want here).
pub fn sandbox_profile_arg(worker_kind: WorkerKind, is_remote: bool) -> &'static str {
    if is_remote {
        sandbox_base_profile(worker_kind)
    } else {
        boss_sandbox_profile_name(worker_kind)
    }
}

/// Refuse a local macOS launch before a pane is spawned if Grok's built-in
/// profile was not disabled. That profile denies the IOKit power-management
/// capability Bazel requires at startup.
pub fn ensure_build_tool_capability(is_remote: bool, sandbox_profile: &str) -> anyhow::Result<()> {
    ensure_build_tool_capability_for_platform(is_remote, sandbox_profile, cfg!(target_os = "macos"))
}

fn ensure_build_tool_capability_for_platform(
    is_remote: bool,
    sandbox_profile: &str,
    is_macos: bool,
) -> anyhow::Result<()> {
    if is_macos && !is_remote && sandbox_profile != "off" {
        anyhow::bail!(
            "Grok worker preflight failed: macOS IOKit power-management access required by Bazel \
             is unavailable under sandbox profile {sandbox_profile:?}; refusing to spawn the worker"
        );
    }
    Ok(())
}

/// Render `$GROK_HOME/sandbox.toml`: a Boss-owned custom profile extending
/// the worker kind's built-in base, adding a kernel-level `deny` of the Boss
/// data dir on top (when known — `None` for a degenerate `events_socket_path`
/// with no parent, which omits the `deny` entry rather than emitting a
/// hazardous empty-string glob). `deny` globs support `*`, `?`, `**`, and
/// character classes — never brace alternation (`{a,b}`), which the
/// investigation found refuses the worker to start entirely (fail-closed on
/// the whole profile, not just the bad entry).
///
/// This path is reachable only for a **local non-macOS** worker: local macOS
/// Grok workers deliberately use `--sandbox off` so repository test actions
/// can install their own hermetic Seatbelt profile. Boss's engine is macOS-only,
/// and remote workers pass `boss_data_dir: None` so no fence is rendered at
/// all. Should a Linux-hosted local worker ever exist, `$GROK_HOME/sessions`
/// would need to stop pointing inside the fenced state root rather than the
/// fence learning an exception.
pub fn render_sandbox_toml(worker_kind: WorkerKind, boss_data_dir: Option<&Path>) -> String {
    let base = sandbox_base_profile(worker_kind);
    let name = boss_sandbox_profile_name(worker_kind);
    let deny_line = match boss_data_dir {
        Some(dir) => format!("deny = [\"{dir}\", \"{dir}/**\"]\n", dir = dir.display()),
        None => "deny = []\n".to_owned(),
    };
    format!(
        "# Boss-owned custom sandbox profile (design T-17). Extends the built-in\n\
         # '{base}' profile with a kernel-enforced deny of the Boss engine data\n\
         # dir (state.db, events socket, dispatch log) — defence in depth behind\n\
         # the Read/Edit --deny rules below and the PreToolUse path guard.\n\
         # Written every write_permission_config run (idempotent overwrite).\n\
         [profiles.{name}]\n\
         extends = \"{base}\"\n\
         {deny_line}"
    )
}

/// Boss's structural `--deny` rule set: the Boss data dir (belt for the
/// sandbox's kernel-level deny above), `rm -rf`, `sudo`, and `bossctl`.
///
/// Every rule uses a tool prefix the investigation confirmed both parses AND
/// is enforced at runtime (`Bash`, `Read`, `Edit` — never a bare/native tool
/// name, which the investigation found accepted-but-inert). `bossctl` has no
/// equivalent `PreToolUse` guard on any driver (Claude fences it only via a
/// settings.json deny rule); this `--deny` set is the *sole* mechanism
/// protecting it for Grok, not a redundant belt.
///
/// `boss_data_dir` is `None` for remote workers (see
/// [`crate::PermissionInput::is_remote`]) — there is no Boss data dir on a
/// remote host, so that pair of rules is omitted rather than fencing off the
/// remote's unrelated `/tmp`.
pub fn structural_deny_rules(
    boss_data_dir: Option<&Path>,
    worker_kind: WorkerKind,
    workspace_path: Option<&Path>,
) -> Vec<String> {
    let mut rules = Vec::new();

    if let Some(dir) = boss_data_dir {
        let dir = dir.display().to_string();
        // Read+Edit only, not Write: Grok's grammar matches the Write tool
        // against `Edit(path)` rules (investigation §Permission rule grammar),
        // same as Claude — a parallel `Write(path)` rule would be dead weight.
        for prefix in ["Read", "Edit"] {
            rules.push(format!("{prefix}({dir})"));
            rules.push(format!("{prefix}({dir}/**)"));
        }
    }

    // Defense in depth for native edits. The Reviewer PreToolUse guard is
    // authoritative for file writes, shell commands and publishing, including
    // on local macOS where the OS sandbox is off.
    if worker_kind == WorkerKind::Reviewer
        && let Some(workspace) = workspace_path
    {
        let workspace = workspace.display().to_string();
        rules.push(format!("Edit({workspace})"));
        rules.push(format!("Edit({workspace}/**)"));
    }

    if worker_kind == WorkerKind::ReviewGuide {
        rules.extend(["Edit(**)".into(), "NotebookEdit(**)".into()]);
        rules.extend(crate::codex::review_guide_deny_rules());
    }

    // Both confirmed-enforced spellings (investigation §B3): the `cmd:*`
    // suffix form and the bare-argument form.
    rules.push("Bash(rm -rf *)".to_owned());
    rules.push("Bash(rm -rf:*)".to_owned());

    // `sudo` / `bossctl`: same `Bash(<literal>)` / `Bash(<literal>:*)` shape
    // already proven enforced for `rm -rf` above — not a novel spelling.
    rules.push("Bash(sudo)".to_owned());
    rules.push("Bash(sudo:*)".to_owned());
    rules.push("Bash(bossctl)".to_owned());
    rules.push("Bash(bossctl:*)".to_owned());
    rules.push("Bash(bossctl-offline)".to_owned());
    rules.push("Bash(bossctl-offline:*)".to_owned());

    rules
}

/// The `--permission-mode <mode>` value to force, if any.
///
/// Delegates to the shared mirror: AnswerAgent, ReviewGuide and Progression
/// force `Some("dontAsk")`. Other kinds return `None` because the pane
/// already carries `--always-approve`.
///
/// `Some` marks a deny-by-default kind, which the flag alone does not
/// deliver: see the module documentation and
/// [`write_restricted_claude_settings`].
pub fn permission_mode_for_worker_kind(worker_kind: WorkerKind) -> Option<&'static str> {
    crate::capability_rules::forced_permission_mode(worker_kind)
}

/// Where Grok reads the Claude-compatible user settings for a worker whose
/// process `HOME` is `process_home`.
pub fn restricted_claude_settings_path(process_home: &Path) -> PathBuf {
    process_home.join(".claude").join("settings.json")
}

/// The Claude-compatible settings document that makes a restricted kind's
/// session deny-by-default, or `None` for a kind that runs under
/// always-approve.
///
/// It carries the mode and nothing else. The allow and deny rules stay on the
/// command line, where [`extra_args`] renders them from the shared tables.
pub fn render_restricted_claude_settings(worker_kind: WorkerKind) -> Option<String> {
    let mode = permission_mode_for_worker_kind(worker_kind)?;
    let document = serde_json::json!({ "permissions": { "defaultMode": mode } });
    Some(format!("{document:#}\n"))
}

/// Write the deny-by-default settings for `worker_kind` under the worker's
/// scoped process `HOME`, returning the path written. For a kind that needs
/// none, remove a file a previous run of this home may have left and return
/// `None`.
///
/// The scoped `HOME` is engine-owned and per run, so this is the only
/// `~/.claude/settings.json` the session can load: provisioning clears the
/// directory and the posture check refuses a launch that still sees the
/// machine owner's copy.
pub fn write_restricted_claude_settings(
    process_home: &Path,
    worker_kind: WorkerKind,
) -> anyhow::Result<Option<PathBuf>> {
    let path = restricted_claude_settings_path(process_home);
    let Some(settings) = render_restricted_claude_settings(worker_kind) else {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing stale {}", path.display()));
            }
        }
        return Ok(None);
    };
    let dir = path.parent().unwrap_or(process_home);
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::write(&path, settings).with_context(|| format!("writing {}", path.display()))?;
    Ok(Some(path))
}

/// Assemble the full `extra_args` the spawn flow must append: `--sandbox`,
/// one `--deny` per structural rule, then `--allow` / `--deny` pairs for a
/// deny-by-default kind, then `--permission-mode` if forced.
/// Order matches [`crate::apply_permission_extra_args`]'s flag/value pairing
/// (every entry immediately followed by its value).
///
/// The forced `--permission-mode` does not by itself make the session
/// deny-by-default (see the module documentation). It stays on the command
/// line because it overrides `--always-approve`: with it present, a pane
/// command that carried always-approve by mistake is still governed by
/// [`write_restricted_claude_settings`] instead of running everything.
pub fn extra_args(
    worker_kind: WorkerKind,
    boss_data_dir: Option<&Path>,
    workspace_path: &Path,
    is_remote: bool,
) -> Vec<String> {
    let sandbox = if grok_sandbox_disabled(is_remote) {
        "off".to_owned()
    } else {
        sandbox_profile_arg(worker_kind, is_remote).to_owned()
    };
    let mut args = vec!["--sandbox".to_owned(), sandbox];
    for rule in structural_deny_rules(boss_data_dir, worker_kind, Some(workspace_path)) {
        args.push("--deny".to_owned());
        args.push(rule);
    }
    // Every kind the engine forces to `dontAsk` must carry its submit verb as
    // a Grok-admissible `--allow` (bare `boss`, never `"$BOSS_BIN"`). Grok
    // ignores `SpawnRequest.settings_path`, so the Claude settings allowlist
    // never reaches it. Of the two spellings each shared `boss` rule comes
    // in, only the bare one ever matches; `hooks::VARIABLE_BOSS_PROGRAM_GUARD_COMMAND`
    // is a belt that redirects a worker off the inert form.
    push_restricted_kind_rules(&mut args, worker_kind);
    if let Some(mode) = permission_mode_for_worker_kind(worker_kind) {
        args.push("--permission-mode".to_owned());
        args.push(mode.to_owned());
    }
    debug_assert!(
        grok_admissible_submit_allow_rule(worker_kind)
            .is_none_or(|rule| args.windows(2).any(|pair| pair == ["--allow", rule])),
        "a deny-by-default Grok launch must --allow the kind's bare-boss submit verb"
    );
    args
}

/// Extra `--deny` / `--allow` pairs for a deny-by-default kind. Empty for
/// kinds that run under always-approve.
fn push_restricted_kind_rules(args: &mut Vec<String>, worker_kind: WorkerKind) {
    let (denies, allows): (Vec<String>, Vec<String>) = match worker_kind {
        WorkerKind::AnswerAgent => (
            crate::capability_rules::answer_agent_deny_rules(),
            crate::capability_rules::answer_agent_allow_rules(),
        ),
        WorkerKind::ReviewGuide => (Vec::new(), crate::codex::review_guide_allow_rules()),
        WorkerKind::Progression => (
            crate::capability_rules::progression_deny_rules(),
            crate::capability_rules::progression_allow_rules(),
        ),
        WorkerKind::Standard | WorkerKind::Reviewer | WorkerKind::Triage => return,
    };
    for rule in denies {
        if !args.windows(2).any(|pair| pair[0] == "--deny" && pair[1] == rule) {
            args.extend(["--deny".into(), rule]);
        }
    }
    for rule in allows {
        args.extend(["--allow".into(), rule]);
    }
}

/// The `--allow` rule that admits this kind's submit verb in the bare `boss`
/// spelling Grok can match. `None` for kinds that are not deny-by-default.
pub fn grok_admissible_submit_allow_rule(worker_kind: WorkerKind) -> Option<&'static str> {
    match worker_kind {
        WorkerKind::AnswerAgent => Some("Bash(boss comment reply:*)"),
        WorkerKind::ReviewGuide => Some("Bash(boss propose review-guide:*)"),
        WorkerKind::Progression => Some("Bash(boss propose:*)"),
        WorkerKind::Standard | WorkerKind::Reviewer | WorkerKind::Triage => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn guide_allows_source_reads_and_submission_and_denies_edits() {
        let args = extra_args(WorkerKind::ReviewGuide, None, Path::new("/repo"), false);
        for rule in crate::codex::review_guide_allow_rules() {
            assert!(args.windows(2).any(|pair| pair == ["--allow", &rule]));
        }
        for rule in crate::codex::review_guide_deny_rules() {
            assert!(args.windows(2).any(|pair| pair == ["--deny", &rule]));
        }
        assert!(args.windows(2).any(|pair| pair == ["--deny", "Edit(**)"]));
        assert!(args.windows(2).any(|pair| pair == ["--permission-mode", "dontAsk"]));
    }

    #[test]
    fn progression_gets_the_shared_allowlist_deny_belt_and_dont_ask_on_every_platform() {
        for is_remote in [false, true] {
            let args = extra_args(WorkerKind::Progression, None, Path::new("/scratch"), is_remote);
            for rule in crate::capability_rules::progression_allow_rules() {
                assert!(
                    args.windows(2).any(|pair| pair == ["--allow", &rule]),
                    "missing allow {rule}"
                );
            }
            for rule in crate::capability_rules::progression_deny_rules() {
                assert!(
                    args.windows(2).any(|pair| pair == ["--deny", &rule]),
                    "missing deny {rule}"
                );
            }
            for rule in [
                "Bash(jj:*)",
                "Bash(git:*)",
                "Edit(**)",
                "NotebookEdit(**)",
                "Bash(cube:*)",
            ] {
                assert!(
                    args.windows(2).any(|pair| pair == ["--deny", rule]),
                    "missing deny {rule}"
                );
            }
            assert!(args.windows(2).any(|pair| pair == ["--permission-mode", "dontAsk"]));
            // Under `dontAsk` an extra `--allow` is the regression that matters:
            // the allow set must be exactly the shared progression table.
            let allows: Vec<&str> = args
                .windows(2)
                .filter(|pair| pair[0] == "--allow")
                .map(|pair| pair[1].as_str())
                .collect();
            let expected_allows = crate::capability_rules::progression_allow_rules();
            assert_eq!(
                allows,
                expected_allows.iter().map(String::as_str).collect::<Vec<_>>(),
                "the --allow set is exactly the shared progression allowlist"
            );
            if cfg!(target_os = "macos") && !is_remote {
                let mut expected: Vec<String> = vec!["--sandbox".into(), "off".into()];
                let mut denies = structural_deny_rules(None, WorkerKind::Progression, Some(Path::new("/scratch")));
                for rule in crate::capability_rules::progression_deny_rules() {
                    if !denies.contains(&rule) {
                        denies.push(rule);
                    }
                }
                for rule in denies {
                    expected.extend(["--deny".into(), rule]);
                }
                for rule in expected_allows {
                    expected.extend(["--allow".into(), rule]);
                }
                expected.extend(["--permission-mode".into(), "dontAsk".into()]);
                assert_eq!(args, expected, "full local macOS Progression argument vector");
            }
            let sandbox = &args[1];
            if is_remote {
                assert_eq!(sandbox, "read-only");
            } else if cfg!(target_os = "macos") {
                assert_eq!(
                    sandbox, "off",
                    "local macOS Grok runs unsandboxed; the rules are the confinement"
                );
            } else {
                assert_eq!(sandbox, "boss-read-only");
            }
        }
    }

    #[test]
    fn restricted_kinds_render_the_deny_by_default_setting_and_others_render_none() {
        for &kind in WorkerKind::ALL {
            match kind {
                WorkerKind::Progression | WorkerKind::AnswerAgent | WorkerKind::ReviewGuide => {
                    let settings = render_restricted_claude_settings(kind).expect("a restricted kind renders settings");
                    let parsed: serde_json::Value = serde_json::from_str(&settings).unwrap();
                    assert_eq!(
                        parsed,
                        serde_json::json!({"permissions": {"defaultMode": "dontAsk"}}),
                        "{kind:?}: the mode and nothing else"
                    );
                }
                WorkerKind::Standard | WorkerKind::Reviewer | WorkerKind::Triage => {
                    assert_eq!(render_restricted_claude_settings(kind), None, "{kind:?}");
                }
            }
        }
    }

    #[test]
    fn restricted_settings_are_written_under_the_scoped_home_and_removed_for_other_kinds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let process_home = tmp.path().join("process-home");
        std::fs::create_dir_all(&process_home).unwrap();
        let expected = process_home.join(".claude").join("settings.json");

        let written = write_restricted_claude_settings(&process_home, WorkerKind::Progression).unwrap();
        assert_eq!(written.as_deref(), Some(expected.as_path()));
        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&expected).unwrap()).unwrap();
        assert_eq!(parsed["permissions"]["defaultMode"], "dontAsk");

        // The same home provisioned for an always-approve kind must not keep it.
        assert_eq!(
            write_restricted_claude_settings(&process_home, WorkerKind::Standard).unwrap(),
            None
        );
        assert!(!expected.exists(), "a stale deny-by-default file must be removed");
        // And removing what is not there is not an error.
        assert_eq!(
            write_restricted_claude_settings(&process_home, WorkerKind::Standard).unwrap(),
            None
        );
    }

    #[test]
    fn sandbox_profile_arg_local_uses_custom_profiles() {
        assert_eq!(sandbox_profile_arg(WorkerKind::Standard, false), "boss-workspace");
        assert_eq!(sandbox_profile_arg(WorkerKind::Reviewer, false), "boss-read-only");
        assert_eq!(sandbox_profile_arg(WorkerKind::Triage, false), "boss-workspace");
        assert_eq!(sandbox_profile_arg(WorkerKind::AnswerAgent, false), "boss-workspace");
    }

    #[test]
    fn sandbox_profile_arg_remote_uses_builtin_name_not_custom() {
        // No sandbox.toml is written for remote workers; naming a custom
        // profile that was never materialised would refuse the worker to
        // start (fail-closed on an unresolvable extends/profile).
        assert_eq!(sandbox_profile_arg(WorkerKind::Reviewer, true), "read-only");
        assert_eq!(sandbox_profile_arg(WorkerKind::Standard, true), "workspace");
    }

    #[test]
    fn build_tool_capability_diagnostic_names_iokit_and_bazel() {
        let error = ensure_build_tool_capability_for_platform(false, "boss-workspace", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("IOKit power-management access"), "{error}");
        assert!(error.contains("Bazel"), "{error}");
        assert!(error.contains("refusing to spawn"), "{error}");
    }

    #[test]
    fn build_tool_capability_accepts_local_standard_off_profile() {
        ensure_build_tool_capability_for_platform(false, "off", true).unwrap();
    }

    #[test]
    fn render_sandbox_toml_extends_builtin_and_denies_data_dir_no_braces() {
        let dir = PathBuf::from("/Users/x/Library/Application Support/Boss");
        let toml = render_sandbox_toml(WorkerKind::Standard, Some(&dir));
        assert!(toml.contains("[profiles.boss-workspace]"), "{toml}");
        assert!(toml.contains("extends = \"workspace\""), "{toml}");
        assert!(toml.contains(&dir.display().to_string()), "{toml}");
        assert!(toml.contains(&format!("{}/**", dir.display())), "{toml}");
        // Investigation: brace alternation refuses the whole profile to start.
        assert!(!toml.contains('{') && !toml.contains('}'), "{toml}");

        let reviewer_toml = render_sandbox_toml(WorkerKind::Reviewer, Some(&dir));
        assert!(reviewer_toml.contains("[profiles.boss-read-only]"), "{reviewer_toml}");
        assert!(reviewer_toml.contains("extends = \"read-only\""), "{reviewer_toml}");
    }

    #[test]
    fn render_sandbox_toml_omits_deny_entry_when_data_dir_unknown() {
        let toml = render_sandbox_toml(WorkerKind::Standard, None);
        assert!(toml.contains("deny = []"), "{toml}");
    }

    #[test]
    fn structural_deny_rules_cover_data_dir_rm_rf_sudo_bossctl() {
        let dir = PathBuf::from("/Users/x/Library/Application Support/Boss");
        let rules = structural_deny_rules(Some(&dir), WorkerKind::Standard, None);
        for expected in [
            format!("Read({})", dir.display()),
            format!("Read({}/**)", dir.display()),
            format!("Edit({})", dir.display()),
            format!("Edit({}/**)", dir.display()),
            "Bash(rm -rf *)".to_owned(),
            "Bash(rm -rf:*)".to_owned(),
            "Bash(sudo)".to_owned(),
            "Bash(sudo:*)".to_owned(),
            "Bash(bossctl)".to_owned(),
            "Bash(bossctl:*)".to_owned(),
            "Bash(bossctl-offline)".to_owned(),
            "Bash(bossctl-offline:*)".to_owned(),
        ] {
            assert!(rules.contains(&expected), "missing {expected:?} in {rules:?}");
        }
        // Never Write(...): dead weight per the investigation's Edit-also-
        // matches-Write finding (same as Claude's grammar).
        assert!(!rules.iter().any(|r| r.starts_with("Write(")), "{rules:?}");
    }

    #[test]
    fn structural_deny_rules_omit_data_dir_pair_when_remote() {
        let rules = structural_deny_rules(None, WorkerKind::Standard, None);
        assert!(!rules.iter().any(|r| r.starts_with("Read(") || r.starts_with("Edit(")));
        assert!(rules.contains(&"Bash(bossctl)".to_owned()));
    }

    #[test]
    fn structural_deny_rules_reviewer_denies_workspace_edit_not_bash() {
        let workspace = PathBuf::from("/tmp/review-ws");
        let rules = structural_deny_rules(None, WorkerKind::Reviewer, Some(&workspace));
        for expected in [
            format!("Edit({})", workspace.display()),
            format!("Edit({}/**)", workspace.display()),
        ] {
            assert!(rules.contains(&expected), "missing {expected:?} in {rules:?}");
        }
        assert!(
            !rules.iter().any(|r| r.starts_with("Read(")),
            "workspace belt is Edit-only: {rules:?}"
        );
        let standard = structural_deny_rules(None, WorkerKind::Standard, Some(&workspace));
        assert!(
            !standard.iter().any(|r| r.contains(&workspace.display().to_string())),
            "standard workers must write their workspace: {standard:?}"
        );
    }

    #[test]
    fn permission_mode_forces_dont_ask_only_for_answer_agent() {
        assert_eq!(
            permission_mode_for_worker_kind(WorkerKind::AnswerAgent),
            Some("dontAsk")
        );
        assert_eq!(permission_mode_for_worker_kind(WorkerKind::Standard), None);
        assert_eq!(permission_mode_for_worker_kind(WorkerKind::Reviewer), None);
        assert_eq!(permission_mode_for_worker_kind(WorkerKind::Triage), None);
    }

    #[test]
    fn progression_gets_the_most_restrictive_posture_never_standard() {
        assert_eq!(sandbox_base_profile(WorkerKind::Progression), "read-only");
        assert_eq!(boss_sandbox_profile_name(WorkerKind::Progression), "boss-read-only");
        assert_ne!(
            sandbox_base_profile(WorkerKind::Progression),
            sandbox_base_profile(WorkerKind::Standard)
        );
        assert_eq!(
            permission_mode_for_worker_kind(WorkerKind::Progression),
            Some("dontAsk")
        );
    }

    #[test]
    fn extra_args_orders_sandbox_then_deny_pairs_then_allow_pairs_then_permission_mode() {
        let dir = PathBuf::from("/boss-data");
        let workspace = PathBuf::from("/ws");
        let args = extra_args(WorkerKind::AnswerAgent, Some(&dir), &workspace, false);
        assert_eq!(args[0], "--sandbox");
        assert_eq!(
            args[1],
            if grok_sandbox_disabled(false) {
                "off"
            } else {
                "boss-workspace"
            }
        );
        // Every --deny / --allow is immediately followed by its rule value.
        let mut i = 2;
        while args[i] == "--deny" {
            assert!(i + 1 < args.len());
            i += 2;
        }
        while args[i] == "--allow" {
            assert!(i + 1 < args.len());
            i += 2;
        }
        assert_eq!(&args[i..], ["--permission-mode", "dontAsk"]);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--allow", "Bash(boss comment reply:*)"]),
            "answer agent submit verb must be Grok-admissible: {args:?}"
        );
        for rule in crate::capability_rules::answer_agent_deny_rules() {
            assert!(
                args.windows(2).any(|pair| pair == ["--deny", &rule]),
                "answer agent deny belt missing {rule}: {args:?}"
            );
        }
    }

    #[test]
    fn every_deny_by_default_kind_admits_its_submit_verb_as_bare_boss() {
        for &kind in WorkerKind::ALL {
            match kind {
                WorkerKind::AnswerAgent | WorkerKind::ReviewGuide | WorkerKind::Progression => {
                    assert_eq!(permission_mode_for_worker_kind(kind), Some("dontAsk"));
                    let settings = render_restricted_claude_settings(kind).expect("dontAsk settings");
                    assert!(settings.contains("dontAsk"), "{kind:?}: {settings}");
                    let args = extra_args(kind, None, Path::new("/ws"), false);
                    let submit = grok_admissible_submit_allow_rule(kind).expect("a restricted kind has a submit verb");
                    assert!(
                        args.windows(2).any(|pair| pair == ["--allow", submit]),
                        "{kind:?}: merged Grok launch must --allow {submit}: {args:?}"
                    );
                    assert!(args.windows(2).any(|pair| pair == ["--permission-mode", "dontAsk"]));
                }
                WorkerKind::Standard | WorkerKind::Reviewer | WorkerKind::Triage => {
                    assert_eq!(grok_admissible_submit_allow_rule(kind), None);
                    assert_eq!(permission_mode_for_worker_kind(kind), None);
                }
            }
        }
    }

    #[test]
    fn extra_args_standard_has_no_permission_mode_tail() {
        let args = extra_args(WorkerKind::Standard, None, Path::new("/ws"), false);
        assert_eq!(args[0], "--sandbox");
        assert_eq!(
            args[1],
            if grok_sandbox_disabled(false) {
                "off"
            } else {
                "boss-workspace"
            }
        );
        assert!(!args.contains(&"--permission-mode".to_owned()));
    }
}
