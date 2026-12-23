//! Canonical coordinator session-directory renderer.
//!
//! Writes `CLAUDE.md`, `AGENTS.md`, and a non-clobbering merge of
//! `.claude/settings.local.json` into a coordinator session directory. The
//! macOS app keeps a byte-identical Swift fallback in
//! `CoordinatorInstructions.swift`; flip `engine_coordinator_prompt_render`
//! off to restore that path with no restart.

mod instructions;
mod permissions;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

pub use instructions::{InstructionDriver, render_instructions};
pub use permissions::{merged_rules, write_settings_local_json};

/// Claude Code's config directory for this process: `CLAUDE_CONFIG_DIR` when
/// set, otherwise `$HOME/.claude`.
pub fn default_claude_config_dir() -> PathBuf {
    boss_engine_utils::claude_config_dir().unwrap_or_else(|| PathBuf::from("/.claude"))
}

/// Existing Claude project-memory directory for `working_directory`.
/// Codex instructions point here; this helper does not create it.
pub fn coordinator_memory_directory(claude_home: &Path, working_directory: &Path) -> PathBuf {
    boss_engine_utils::claude_projects_dir(claude_home, working_directory).join("memory")
}

/// Writes the coordinator's Claude instructions (`CLAUDE.md`), Codex
/// instructions (`AGENTS.md`), and Claude tool-permission settings
/// (`.claude/settings.local.json`) into `session_dir`.
///
/// Always rewrites the instruction files so prompt iterations take effect
/// on the next session start. Settings are merged rather than clobbered.
/// `claude_home` is used only to name the existing project-memory path in
/// `AGENTS.md`; this renderer never creates that store.
pub fn render_session_directory(
    session_dir: &Path,
    direct_developer_mode: bool,
    claude_home: Option<&Path>,
) -> Result<()> {
    render_session_directory_with_memory(session_dir, direct_developer_mode, claude_home, None)
}

/// Like [`render_session_directory`], optionally pointing Codex's `AGENTS.md`
/// at a shared canonical project-memory directory (for secondary coordinator
/// instances that share `main`'s operator memory store).
pub fn render_session_directory_with_memory(
    session_dir: &Path,
    direct_developer_mode: bool,
    claude_home: Option<&Path>,
    memory_directory_override: Option<&Path>,
) -> Result<()> {
    std::fs::create_dir_all(session_dir)
        .with_context(|| format!("create coordinator session directory {}", session_dir.display()))?;
    let claude_dir = session_dir.join(".claude");
    std::fs::create_dir_all(&claude_dir).with_context(|| format!("create {}", claude_dir.display()))?;

    let claude_md = render_instructions(InstructionDriver::Claude, direct_developer_mode, None);
    let claude_md_path = session_dir.join("CLAUDE.md");
    boss_engine_utils::atomic_blob::write_blob_atomic(&claude_md_path, claude_md.as_bytes())
        .with_context(|| format!("write {}", claude_md_path.display()))?;

    let memory_directory = match memory_directory_override {
        Some(override_dir) => override_dir.to_path_buf(),
        None => {
            let resolved_home = claude_home
                .map(Path::to_path_buf)
                .unwrap_or_else(default_claude_config_dir);
            coordinator_memory_directory(&resolved_home, session_dir)
        }
    };
    let agents_md = render_instructions(
        InstructionDriver::Codex,
        direct_developer_mode,
        Some(memory_directory.as_path()),
    );
    let agents_md_path = session_dir.join("AGENTS.md");
    boss_engine_utils::atomic_blob::write_blob_atomic(&agents_md_path, agents_md.as_bytes())
        .with_context(|| format!("write {}", agents_md_path.display()))?;

    write_settings_local_json(&claude_dir.join("settings.local.json"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn render_session_directory_writes_claude_codex_and_settings() {
        let tmp = TempDir::new().unwrap();
        let session = tmp.path().join("boss-session");
        let claude_home = tmp.path().join("claude-home");
        render_session_directory(&session, false, Some(&claude_home)).unwrap();

        let claude_md = std::fs::read_to_string(session.join("CLAUDE.md")).unwrap();
        let agents_md = std::fs::read_to_string(session.join("AGENTS.md")).unwrap();
        assert_eq!(claude_md, render_instructions(InstructionDriver::Claude, false, None));
        let expected_memory = coordinator_memory_directory(&claude_home, &session);
        assert_eq!(
            agents_md,
            render_instructions(InstructionDriver::Codex, false, Some(&expected_memory))
        );
        assert!(claude_md.starts_with("# The Boss\n"));
        assert!(agents_md.contains("fork_turns: \"none\""));
        assert!(agents_md.contains(expected_memory.to_str().unwrap()));
        assert!(!expected_memory.exists());
        assert!(session.join(".claude").join("settings.local.json").is_file());
    }

    #[test]
    fn dump_goldens_when_requested() {
        if std::env::var_os("DUMP_GOLDENS").is_none() {
            return;
        }
        let dir = PathBuf::from(std::env::var_os("TEST_UNDECLARED_OUTPUTS_DIR").expect("TEST_UNDECLARED_OUTPUTS_DIR"));
        std::fs::create_dir_all(&dir).unwrap();
        let memory = PathBuf::from("/tmp/claude-home/projects/-tmp-session/memory");
        for (name, driver, ddm, mem) in [
            ("claude_standard.txt", InstructionDriver::Claude, false, None),
            ("claude_direct.txt", InstructionDriver::Claude, true, None),
            (
                "codex_standard.txt",
                InstructionDriver::Codex,
                false,
                Some(memory.as_path()),
            ),
            (
                "codex_direct.txt",
                InstructionDriver::Codex,
                true,
                Some(memory.as_path()),
            ),
        ] {
            std::fs::write(dir.join(name), render_instructions(driver, ddm, mem)).unwrap();
        }
    }

    #[test]
    fn memory_directory_encoding_matches_claude_project_layout() {
        let home = Path::new("/tmp/claude-config");
        let working = Path::new("/tmp/boss-test abc.boss-session");
        assert_eq!(
            boss_engine_utils::encode_claude_project_dir_name(working),
            "-tmp-boss-test-abc-boss-session"
        );
        assert_eq!(
            coordinator_memory_directory(home, working).as_path(),
            Path::new("/tmp/claude-config/projects/-tmp-boss-test-abc-boss-session/memory")
        );
    }
}
