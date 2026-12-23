//! Byte-identical goldens for the canonical coordinator instruction renderer.
//!
//! `DUMP_GOLDENS=1` on `//tools/boss/engine/coordinator-prompt:coordinator-prompt_test`
//! writes fresh files into `TEST_UNDECLARED_OUTPUTS_DIR`. Copy those into
//! `testdata/` (`.txt`, so oxfmt cannot wrap prompt bytes) and keep the Swift
//! fallback in `CoordinatorInstructions.swift` matching the same files
//! (see `CoordinatorInstructionsTests`).

use std::path::Path;

use boss_engine_coordinator_prompt::{InstructionDriver, render_instructions};

#[test]
fn rendered_instructions_match_goldens() {
    let memory = Path::new("/tmp/claude-home/projects/-tmp-session/memory");
    let cases = [
        (
            include_str!("../testdata/claude_standard.txt"),
            InstructionDriver::Claude,
            false,
            None,
        ),
        (
            include_str!("../testdata/claude_direct.txt"),
            InstructionDriver::Claude,
            true,
            None,
        ),
        (
            include_str!("../testdata/codex_standard.txt"),
            InstructionDriver::Codex,
            false,
            Some(memory),
        ),
        (
            include_str!("../testdata/codex_direct.txt"),
            InstructionDriver::Codex,
            true,
            Some(memory),
        ),
    ];
    for (golden, driver, direct_developer_mode, memory_directory) in cases {
        assert_eq!(
            render_instructions(driver, direct_developer_mode, memory_directory),
            golden,
            "{driver:?} direct_developer_mode={direct_developer_mode} drifted from testdata"
        );
    }
}
