import XCTest
@testable import Boss

final class CoordinatorInstructionsTests: XCTestCase {
    private func withScratchSession(_ body: (URL) throws -> Void) rethrows {
        let dir = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"]
                ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        .appendingPathComponent("CoordinatorInstructionsTests-\(UUID().uuidString)")
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        try body(dir)
    }

    func testClaudePromptKeepsProviderWordingAndOmitsCodexTools() {
        let prompt = coordinatorInstructions(
            driver: .claude,
            directDeveloperMode: false,
            memoryDirectory: nil
        )
        XCTAssertEqual(prompt, bossSystemPrompt(directDeveloperMode: false))
        XCTAssertTrue(prompt.contains("single coordinating Claude Code session"))
        XCTAssertTrue(prompt.contains("run_in_background: false"))
        XCTAssertTrue(prompt.contains("auto-mode classifier"))
        XCTAssertTrue(prompt.contains("runtime `CLAUDE.md`"))
        XCTAssertFalse(prompt.contains("spawn_agent"))
        XCTAssertFalse(prompt.contains("fork_turns"))
        XCTAssertFalse(prompt.contains("wait_agent"))
        XCTAssertFalse(prompt.contains("## Existing coordinator memory"))
        XCTAssertTrue(prompt.contains("not in recall.\n\n## Session handoff"))
        XCTAssertTrue(prompt.contains("`boss/T19`"))
        XCTAssertTrue(prompt.contains("`flunge/P12`"))
        XCTAssertTrue(prompt.contains("`T19`, `19`, `#19`"))
        XCTAssertTrue(prompt.contains("no scratch file, no Write tool"))
        XCTAssertTrue(prompt.contains("**whole** Bash command"))
        XCTAssertTrue(prompt.contains("Subagents of a Boss coordinator session share a single scratchpad directory"))
        XCTAssertTrue(prompt.contains("tools/boss/engine/coordinator-prompt"))
        XCTAssertTrue(prompt.contains("the Swift fallback"))
    }

    func testCodexPromptRequiresFreshBackgroundChildrenAndMemoryIndex() {
        let memory = URL(fileURLWithPath: "/tmp/claude-home/projects/-tmp-session/memory", isDirectory: true)
        let prompt = coordinatorInstructions(
            driver: .codex,
            directDeveloperMode: false,
            memoryDirectory: memory
        )
        XCTAssertTrue(prompt.contains("single coordinating Codex session"))
        XCTAssertTrue(prompt.contains("runtime `AGENTS.md`"))
        XCTAssertTrue(prompt.contains("fork_turns: \"none\""))
        XCTAssertTrue(prompt.contains("never `\"all\"` and never omit `fork_turns`"))
        XCTAssertTrue(prompt.contains("Do not call `wait_agent` synchronously"))
        XCTAssertTrue(prompt.contains("Never put the credential in `AGENTS.md`"))
        XCTAssertTrue(prompt.contains("## Existing coordinator memory"))
        XCTAssertTrue(prompt.contains(memory.appendingPathComponent("MEMORY.md").path))
        XCTAssertTrue(prompt.contains(memory.path))
        XCTAssertTrue(prompt.contains("Do not create a competing Codex memory store"))
        XCTAssertTrue(prompt.contains("not in recall.\n\n## Existing coordinator memory"))
        XCTAssertTrue(prompt.contains("facts about the operator only.\n\n## Session handoff"))
        XCTAssertFalse(prompt.contains("run_in_background: false"))
        XCTAssertFalse(prompt.contains("auto-mode classifier"))
        XCTAssertFalse(prompt.contains("untrusted"))
        XCTAssertTrue(prompt.contains("no scratch file, no file-write tool"))
        XCTAssertFalse(prompt.contains("no Write tool"))
        XCTAssertTrue(prompt.contains("argv prefix from the start of the command"))
        XCTAssertTrue(prompt.contains("boss --json project delete"))
        XCTAssertFalse(prompt.contains("**whole** Bash command"))
        XCTAssertFalse(prompt.contains("share a single scratchpad directory"))
        XCTAssertTrue(prompt.contains("Concurrent subagents must not collide on temp files"))
        XCTAssertTrue(prompt.contains("`boss/T19`"))
        XCTAssertTrue(prompt.contains("`flunge/P12`"))
    }

    func testCodexAgentsMdFitsWithinProjectDocMaxBytes() {
        let longMemory = URL(
            fileURLWithPath: "/Users/example/Library/Application Support/Boss/boss-session/projects/-Users-example-Library-Application-Support-Boss-boss-session/memory",
            isDirectory: true
        )
        let budget = CoordinatorPermissionsPolicy.codexProjectDocMaxBytes
        let headroom = 32 * 1024
        for directDeveloperMode in [false, true] {
            let prompt = coordinatorInstructions(
                driver: .codex,
                directDeveloperMode: directDeveloperMode,
                memoryDirectory: longMemory
            )
            let byteCount = prompt.utf8.count
            XCTAssertGreaterThan(
                byteCount,
                32 * 1024,
                "AGENTS.md exceeds Codex's 32 KiB default, so explicit project_doc_max_bytes is required"
            )
            XCTAssertLessThanOrEqual(
                byteCount + headroom,
                budget,
                "Rendered AGENTS.md (\(byteCount) bytes, directDeveloperMode=\(directDeveloperMode)) must fit within project_doc_max_bytes (\(budget)) with at least \(headroom) bytes of headroom"
            )
        }
    }

    /// Codex's read-only sandbox refuses a heredoc's temp file, so its
    /// instructions name the inline write the approved `boss handoff` rule
    /// runs unattended; Claude keeps the stdin heredoc.
    func testCodexHandoffWriteIsInlineAndClaudeKeepsStdin() {
        let memory = URL(fileURLWithPath: "/tmp/memory", isDirectory: true)
        let codex = coordinatorInstructions(driver: .codex, directDeveloperMode: false, memoryDirectory: memory)
        XCTAssertTrue(codex.contains("`boss handoff write --authorization AUTHORIZATION --text '<handoff>'`"))
        XCTAssertTrue(codex.contains("every `'` in it written as `'\"'\"'`"))
        XCTAssertTrue(codex.contains("Never use a heredoc, pipe, redirection"))
        let claude = coordinatorInstructions(driver: .claude, directDeveloperMode: false, memoryDirectory: memory)
        XCTAssertFalse(claude.contains("--text"))
        XCTAssertTrue(claude.contains("from stdin with a heredoc"))
        for prompt in [codex, claude] {
            XCTAssertTrue(prompt.contains("run the `boss handoff write` command that reset message names"))
        }
    }

    func testSharedGuidanceAndHandoffStayInBothDrivers() {
        for driver in [CoordinatorInstructionDriver.claude, .codex] {
            let prompt = coordinatorInstructions(
                driver: driver,
                directDeveloperMode: false,
                memoryDirectory: URL(fileURLWithPath: "/tmp/memory", isDirectory: true)
            )
            XCTAssertTrue(prompt.hasPrefix("# The Boss\n"))
            XCTAssertTrue(prompt.contains("## Session handoff (what survives your own restart)"))
            XCTAssertTrue(prompt.contains("boss handoff write --authorization AUTHORIZATION -"))
            XCTAssertTrue(prompt.contains("boss handoff verify --authorization <id>"))
            XCTAssertTrue(prompt.contains("## Coordinator threads"))
            XCTAssertTrue(prompt.contains("Never run `boss coordinator thread tag` as routine per-turn bookkeeping"))
            XCTAssertTrue(prompt.contains("boss coordinator thread list"))
            XCTAssertTrue(prompt.contains("boss coordinator thread show <id-or-title>"))
            XCTAssertTrue(prompt.contains("## Active coordinator threads"))
            XCTAssertTrue(prompt.contains("## Take-the-conn (break-glass, per-ask)"))
            XCTAssertTrue(prompt.contains("## Product-specific guidance lives in each repo's `BOSS_COORDINATOR.md`"))
            XCTAssertTrue(prompt.contains("## Reasoning classification"))
            XCTAssertTrue(prompt.contains("## Parity and port tasks"))
            XCTAssertTrue(prompt.contains("(PR #973 merged an iOS recommendations port"))
        }
    }

    func testDirectDeveloperModeSelectsFilingGuidanceOnBothDrivers() {
        for driver in [CoordinatorInstructionDriver.claude, .codex] {
            let standard = coordinatorInstructions(
                driver: driver,
                directDeveloperMode: false,
                memoryDirectory: nil
            )
            let direct = coordinatorInstructions(
                driver: driver,
                directDeveloperMode: true,
                memoryDirectory: nil
            )
            XCTAssertTrue(standard.contains("file it upstream with `boss shake`"))
            XCTAssertFalse(standard.contains("Direct Boss developer mode is active"))
            XCTAssertTrue(direct.contains("Direct Boss developer mode is active"))
            XCTAssertTrue(direct.contains("file it as a chore against the Boss product"))
        }
    }

    func testMemoryDirectoryEncodingMatchesClaudeProjectLayout() {
        let home = URL(fileURLWithPath: "/tmp/claude-config", isDirectory: true)
        let working = URL(fileURLWithPath: "/tmp/boss-test abc.boss-session", isDirectory: true)
        XCTAssertEqual(
            claudeEncodedProjectDirectoryName(workingDirectory: working),
            "-tmp-boss-test-abc-boss-session"
        )
        XCTAssertEqual(
            coordinatorMemoryDirectory(claudeHome: home, workingDirectory: working).path,
            "/tmp/claude-config/projects/-tmp-boss-test-abc-boss-session/memory"
        )
    }

    func testRenderSessionDirectoryWritesClaudeCodexAndSettings() throws {
        try withScratchSession { session in
            let claudeHome = session.appendingPathComponent("claude-home", isDirectory: true)
            renderCoordinatorSessionDirectory(
                at: session,
                directDeveloperMode: false,
                claudeHome: claudeHome
            )

            let claudeMd = try String(
                contentsOf: session.appendingPathComponent("CLAUDE.md"),
                encoding: .utf8
            )
            let agentsMd = try String(
                contentsOf: session.appendingPathComponent("AGENTS.md"),
                encoding: .utf8
            )
            XCTAssertEqual(
                claudeMd,
                coordinatorInstructions(driver: .claude, directDeveloperMode: false, memoryDirectory: nil)
            )
            let expectedMemoryDir = coordinatorMemoryDirectory(
                claudeHome: claudeHome,
                workingDirectory: session
            )
            XCTAssertEqual(
                agentsMd,
                coordinatorInstructions(
                    driver: .codex,
                    directDeveloperMode: false,
                    memoryDirectory: expectedMemoryDir
                )
            )
            XCTAssertTrue(claudeMd.hasPrefix("# The Boss\n"))
            XCTAssertTrue(claudeMd.contains("## Parity and port tasks"))
            XCTAssertTrue(agentsMd.hasPrefix("# The Boss\n"))
            XCTAssertTrue(agentsMd.contains("## Parity and port tasks"))
            XCTAssertTrue(agentsMd.contains("fork_turns: \"none\""))
            let expectedMemory = expectedMemoryDir.path
            XCTAssertTrue(agentsMd.contains(expectedMemory))
            XCTAssertFalse(FileManager.default.fileExists(atPath: expectedMemory))

            let settings = session
                .appendingPathComponent(".claude")
                .appendingPathComponent("settings.local.json")
            XCTAssertTrue(FileManager.default.fileExists(atPath: settings.path))
        }
    }

    func testEngineCoordinatorPromptRenderDefaultsOnAndHonorsToml() {
        XCTAssertTrue(engineCoordinatorPromptRenderEnabled(fromContents: nil))
        XCTAssertTrue(engineCoordinatorPromptRenderEnabled(fromContents: ""))
        XCTAssertTrue(engineCoordinatorPromptRenderEnabled(fromContents: "other_flag = false\n"))
        XCTAssertTrue(engineCoordinatorPromptRenderEnabled(fromContents: "engine_coordinator_prompt_render = true\n"))
        XCTAssertFalse(engineCoordinatorPromptRenderEnabled(fromContents: "engine_coordinator_prompt_render = false\n"))
        XCTAssertFalse(
            engineCoordinatorPromptRenderEnabled(
                fromContents: "# comment\nengine_coordinator_prompt_render = false\n"
            )
        )
    }

    /// Swift fallback must stay byte-identical to the canonical Rust renderer
    /// goldens in `tools/boss/engine/coordinator-prompt/testdata` (`.txt` files).
    func testRenderedInstructionsMatchEngineGoldens() throws {
        let memory = URL(
            fileURLWithPath: "/tmp/claude-home/projects/-tmp-session/memory",
            isDirectory: true
        )
        let cases: [(String, CoordinatorInstructionDriver, Bool, URL?)] = [
            ("claude_standard.txt", .claude, false, nil),
            ("claude_direct.txt", .claude, true, nil),
            ("codex_standard.txt", .codex, false, memory),
            ("codex_direct.txt", .codex, true, memory),
        ]
        for (name, driver, directDeveloperMode, memoryDirectory) in cases {
            let golden = try coordinatorPromptGolden(named: name)
            let rendered = coordinatorInstructions(
                driver: driver,
                directDeveloperMode: directDeveloperMode,
                memoryDirectory: memoryDirectory
            )
            XCTAssertEqual(
                rendered,
                golden,
                "\(name) drifted from tools/boss/engine/coordinator-prompt/testdata"
            )
        }
    }

    @MainActor
    func testTurningRenderFlagOffMakesLiveModelWriteInstructions() async throws {
        let dir = try scratchDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let flags = dir.appendingPathComponent("feature-flags.toml")
        let session = dir.appendingPathComponent("engine.boss-session")
        let claudeMd = session.appendingPathComponent("CLAUDE.md")
        let model = BossPaneModel(
            environment: [
                "BOSS_SOCKET_PATH": dir.appendingPathComponent("engine.sock").path,
                "BOSS_FEATURE_FLAGS_PATH": flags.path,
            ],
            renderFlagPollInterval: .milliseconds(10)
        )
        // Flag on: a directory with no instructions must not exist, so a
        // flag-off launch cannot accept it.
        XCTAssertFalse(FileManager.default.fileExists(atPath: session.path))

        try FileManager.default.createDirectory(at: session, withIntermediateDirectories: true)
        try "stale engine prompt".write(to: claudeMd, atomically: true, encoding: .utf8)
        try "engine_coordinator_prompt_render = false\n".write(to: flags, atomically: true, encoding: .utf8)

        let expected = bossSystemPrompt(directDeveloperMode: false)
        let deadline = ContinuousClock.now + .seconds(10)
        while (try? String(contentsOf: claudeMd, encoding: .utf8)) != expected, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(try String(contentsOf: claudeMd, encoding: .utf8), expected)
        for name in ["AGENTS.md", ".claude/settings.local.json"] {
            XCTAssertTrue(FileManager.default.fileExists(atPath: session.appendingPathComponent(name).path), name)
        }

        // Preparation before a registration or reset is synchronous.
        try FileManager.default.removeItem(at: claudeMd)
        model.prepareSessionDirectory()
        XCTAssertEqual(try String(contentsOf: claudeMd, encoding: .utf8), expected)
    }

    func testIsolatedSocketIgnoresInheritedProductionFlagOverrides() throws {
        try withScratchSession { dir in
            let production = dir.appendingPathComponent("Library/Application Support/Boss")
            try FileManager.default.createDirectory(at: production, withIntermediateDirectories: true)
            let productionFlags = production.appendingPathComponent("feature-flags.toml")
            try "engine_coordinator_prompt_render = true\n"
                .write(to: productionFlags, atomically: true, encoding: .utf8)
            try "engine_coordinator_prompt_render = false\n"
                .write(to: dir.appendingPathComponent("feature-flags.toml"), atomically: true, encoding: .utf8)

            XCTAssertFalse(
                engineCoordinatorPromptRenderEnabled(environment: [
                    "BOSS_SOCKET_PATH": dir.appendingPathComponent("engine.sock").path,
                    "BOSS_FEATURE_FLAGS_PATH": productionFlags.path,
                    "BOSS_DB_PATH": production.appendingPathComponent("state.db").path,
                ])
            )
        }
    }

    private func scratchDirectory() throws -> URL {
        let dir = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        .appendingPathComponent("CoordinatorInstructionsTests-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func coordinatorPromptGolden(named name: String) throws -> String {
        let env = ProcessInfo.processInfo.environment
        let root = try XCTUnwrap(env["TEST_SRCDIR"], "TEST_SRCDIR")
        let workspace = try XCTUnwrap(env["TEST_WORKSPACE"], "TEST_WORKSPACE")
        let url = URL(fileURLWithPath: root)
            .appendingPathComponent(workspace)
            .appendingPathComponent("tools/boss/engine/coordinator-prompt/testdata")
            .appendingPathComponent(name)
        return try String(contentsOf: url, encoding: .utf8)
    }
}
