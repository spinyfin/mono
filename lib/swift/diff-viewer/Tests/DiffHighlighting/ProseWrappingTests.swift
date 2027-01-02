import DiffHighlighting
import DiffModel
import Foundation
import XCTest

@MainActor
final class ProseWrappingTests: XCTestCase {
    private let highlighter = FullFileHighlighter()

    private func highlight(_ source: String, _ language: HighlightLanguage) async throws -> FileSyntaxHighlights {
        try await highlighter.highlight(contents: Data(source.utf8), language: language)
    }

    // MARK: Rust

    func testRustCommentsDocCommentsRawStringsAndMixedLines() async throws {
        let source = """
        // This is a long line comment explaining why the scheduler orders tasks before dispatching them.
        /// Documentation comment describing the invariant that every retry keeps its original attempt identifier.
        //! Module documentation explaining how the transport retries transient failures without duplicating writes.
        let value = 42; // Trailing comment explaining the threshold value should never wrap inside a mixed line.
        let single = "A single-line string literal with plenty of prose words inside it should never wrap.";
        /*
         * Block comment prose line describing a subtle interaction between caching layers and eviction timing.
         *   fn example_code() { let x = 1; }
         */
        let prose = r#"
            This paragraph inside a Rust raw string explains the whole recovery procedure in plain English sentences.
        "#;
        let sql = r#"
            SELECT id, title, description_text
            FROM work_items
            WHERE status = 'pending' AND description_text IS NOT NULL
        "#;
        let json = r#"{
            "message": "This is a long description inside a JSON payload that must stay unwrapped.",
            "status": "ok"
        }"#;
        let table = r#"
            | Column A | Column B | Column C |
            | -------- | -------- | -------- |
            | alpha    | beta     | gamma    |
        "#;
        let diagram = r#"
            +-------------+-------------+
            | Worker Pool | Queue Depth |
            +-------------+-------------+
        "#;
        """
        let result = try await highlight(source, .rust)
        let lines = source.components(separatedBy: "\n")

        XCTAssertEqual(result.wrapOffset(at: 1), 3) // "// "
        XCTAssertEqual(result.wrapOffset(at: 2), 4) // "/// "
        XCTAssertEqual(result.wrapOffset(at: 3), 4) // "//! "
        XCTAssertNil(result.wrapOffset(at: 4), "Trailing comment mixes code and text")
        XCTAssertNil(result.wrapOffset(at: 5), "Single-line string must not wrap")
        XCTAssertEqual(result.wrapOffset(at: 7), 3) // " * "
        XCTAssertNil(result.wrapOffset(at: 8), "Code inside block comment must not wrap")
        XCTAssertNil(result.wrapOffset(at: 10), "Raw string opener must not wrap")
        XCTAssertEqual(result.wrapOffset(at: 11), 4) // leading indentation inside raw string
        XCTAssertNil(result.wrapOffset(at: 12), "Raw string closer must not wrap")
        for lineNumber in 13...26 {
            XCTAssertNil(result.wrapOffset(at: lineNumber),
                         "Structured string line \(lineNumber) must not wrap: \(lines[lineNumber - 1])")
        }
        // Fenced code inside Rust doc comment
        let docWithFence = """
        /// Intro sentence explaining how to call the helper safely across threads.
        /// ```rust
        /// let result = compute_something_with_a_very_long_explanatory_comment_inside_code();
        /// // This looks like a prose comment inside a fenced code block and must stay unwrapped.
        /// ```
        /// Closing sentence explaining what the returned value guarantees for callers.
        """
        let fenceResult = try await highlight(docWithFence, .rust)
        XCTAssertEqual(fenceResult.wrapOffset(at: 1), 4)
        XCTAssertNil(fenceResult.wrapOffset(at: 2))
        XCTAssertNil(fenceResult.wrapOffset(at: 3))
        XCTAssertNil(fenceResult.wrapOffset(at: 4))
        XCTAssertNil(fenceResult.wrapOffset(at: 5))
        XCTAssertEqual(fenceResult.wrapOffset(at: 6), 4)
    }

    // MARK: Swift

    func testSwiftCommentsAndBossPaneModelStyleMarkdownString() async throws {
        let source = #"""
        /// Summary sentence explaining how the coordinator session preserves operator facts across restarts.
        let x = 1 // Inline trailing comment with enough words should never wrap.
        let oneLine = "Single line Swift string with lots of words should never wrap."
        let prompt = """
            ## Session handoff (what survives your own restart)

            Your session can end without warning: a Claude Code update, an app restart, a crash, or the engine's restart ceiling replaces you with a fresh session that has none of your context.

            ```sh
            boss handoff write - <<'HANDOFF'
            ## World state (operator-stated; timestamp each)
            - 2026-09-02 19:22 PDT: greyarea CI host is shut down; its disk was raised to 2G. Do not attribute new failures to it.
            HANDOFF
            ```

            **When to refresh it:** rewrite the whole handoff in the same turn whenever the operator states a fact that changes the world, makes a decision, or tells you not to do something.

            Value is \(currentValue) and this interpolated line should never wrap even though it reads like prose.
            """
        """#
        let result = try await highlight(source, .swift)
        XCTAssertEqual(result.wrapOffset(at: 1), 4) // "/// "
        XCTAssertNil(result.wrapOffset(at: 2))
        XCTAssertNil(result.wrapOffset(at: 3))
        XCTAssertNil(result.wrapOffset(at: 4), "Opening delimiter line")
        XCTAssertEqual(result.wrapOffset(at: 5), 4) // Heading prose
        XCTAssertEqual(result.wrapOffset(at: 7), 4) // Paragraph prose
        // Lines 9-14 are fenced sh block
        for lineNumber in 9...14 {
            XCTAssertNil(result.wrapOffset(at: lineNumber), "Fenced line \(lineNumber) must not wrap")
        }
        XCTAssertEqual(result.wrapOffset(at: 16), 4) // Refresh paragraph
        XCTAssertNil(result.wrapOffset(at: 18), "Interpolated line must not wrap")
        XCTAssertNil(result.wrapOffset(at: 19), "Closing delimiter line")
    }

    func testSwiftPromptWithBacktickShellReferencesWraps() async throws {
        let source = #"""
        let prompt = """
            The Boss session launches with `$BOSS_BIN_DIR` prepended to `PATH`,
            pointing at the binaries bundled inside this app bundle for the session.
            command for a worker to run, or when in doubt), use `$BOSS_BIN`
            (full path to `boss`) or `$BOSS_BIN_DIR/bossctl`. Never substitute
            ### 4. Heredoc for descriptions with backticks / `$vars`
            Use `--description "$(cat <<'EOF' … EOF)"` when the description contains code, file paths, or shell metacharacters.
            """
        """#
        let result = try await highlight(source, .swift)
        let lines = source.components(separatedBy: "\n")
        let prose = [
            "The Boss session launches",
            "use `$BOSS_BIN`",
            "or `$BOSS_BIN_DIR/bossctl`",
            "Heredoc for descriptions",
            "Use `--description",
        ]
        for fragment in prose {
            let index = try XCTUnwrap(lines.firstIndex { $0.contains(fragment) }, fragment)
            XCTAssertNotNil(result.wrapOffset(at: index + 1), fragment)
        }
    }

    func testMarkdownInlineCodeSpanOpenersWrapProse() async throws {
        let proseLines = [
            "`$BOSS_BIN_DIR` is the bundled binary directory for this session.",
            "Use `$BOSS_BIN_DIR` to find the bundled binary directory for this session.",
            "Use\t`$BOSS_BIN_DIR` to find the bundled binary directory for this session.",
            "Use (`$BOSS_BIN_DIR`) to find the bundled binary directory for this session.",
            "Use **`$BOSS_BIN_DIR`** to find the bundled binary directory for this session.",
            "Check `$?` after the command to learn whether the previous step succeeded.",
            "The value `$!` names the most recent background process for this session.",
            "Forward `$@` so every argument reaches the wrapped program without changes.",
            "Write `$(...)` when the description needs the output of another command.",
            "Run `$BOSS_BIN propose done` once the work for this session is finished.",
            "Run `git add *` before `$BOSS_BIN` is used by the rest of the session.",
        ]
        for proseLine in proseLines {
            let source = #"""
            let prompt = """
                \#(proseLine)
                This second prose line gives the string enough ordinary words to wrap.
                """
            """#
            let result = try await highlight(source, .swift)
            XCTAssertEqual(result.wrapOffset(at: 2), 4, proseLine)
        }
    }

    func testShellScriptExpansionsAndBacktickCommandsStayUnwrapped() async throws {
        let scriptLines = [
            "branch=`git rev-parse $REF`",
            "$(cat file)",
            "printf `$CMD`",
            "child=$!",
            // A space before the opening backtick makes this look like a
            // Markdown code span, but the span itself starts with shell.
            "run `git rev-parse $REF`",
            "run `child=$!`",
            "run `y=\"$(pwd)\"`",
            "run `ls $DIR`",
            "run `echo $CMD`",
            "run `$CMD",
        ]
        for scriptLine in scriptLines {
            let source = #"""
            let script = """
                \#(scriptLine)
                This prose sentence would wrap if the whole string were not detected as a script.
                """
            """#
            let result = try await highlight(source, .swift)
            for lineNumber in 1...4 {
                XCTAssertNil(result.wrapOffset(at: lineNumber),
                             "\(scriptLine) line \(lineNumber) must not wrap")
            }
        }
    }

    func testFencedShellInsideWrappingStringStaysUnwrapped() async throws {
        let source = #"""
        let prompt = """
            This paragraph explains the deployment procedure in ordinary prose for reviewers reading the guide.
            ```sh
            run `git rev-parse $REF`
            printf `$CMD`
            ```
            This closing paragraph explains what the deployment command guarantees for callers.
            """
        """#
        let result = try await highlight(source, .swift)
        XCTAssertEqual(result.wrapOffset(at: 2), 4)
        for lineNumber in 3...6 {
            XCTAssertNil(result.wrapOffset(at: lineNumber),
                         "Fenced line \(lineNumber) must not wrap")
        }
        XCTAssertEqual(result.wrapOffset(at: 7), 4)
    }

    func testSwiftRawMultilineStringWrapsProseAndSkipsInterpolation() async throws {
        let source = ##"""
        let raw = #"""
            This paragraph inside a Swift raw multi-line string explains the whole recovery procedure in plain English sentences.
            Value is \#(currentValue) and this interpolated line should never wrap even though it reads like prose.
            """#
        """##
        let result = try await highlight(source, .swift)
        XCTAssertNil(result.wrapOffset(at: 1), "Raw string opener must not wrap")
        XCTAssertEqual(result.wrapOffset(at: 2), 4)
        XCTAssertNil(result.wrapOffset(at: 3), "Interpolated raw-string line must not wrap")
        XCTAssertNil(result.wrapOffset(at: 4), "Raw string closer must not wrap")
    }

    // MARK: TypeScript & TSX

    func testTypeScriptCommentsJSDocAndTemplateLiterals() async throws {
        let source = """
        // Line comment explaining why the retry loop backs off exponentially between attempts.
        /**
         * JSDoc description explaining that this formatter preserves original line endings when copying text.
         */
        const a = 1; // Trailing comment that must stay unwrapped on a mixed line.
        const single = "A single line string with plenty of English words must not wrap.";
        const instructions = `
          Please review the generated release notes carefully before publishing them to the main channel.
          SELECT id, name FROM releases WHERE published = false AND channel = 'beta'
        `;
        const withSub = `
          The value ${user.displayName} appears inside a template substitution and must not wrap.
        `;
        """
        for language in [HighlightLanguage.typeScript, .tsx] {
            let result = try await highlight(source, language)
            XCTAssertEqual(result.wrapOffset(at: 1), 3, language.rawValue)
            XCTAssertEqual(result.wrapOffset(at: 3), 3, language.rawValue) // " * "
            XCTAssertNil(result.wrapOffset(at: 5), language.rawValue)
            XCTAssertNil(result.wrapOffset(at: 6), language.rawValue)
            XCTAssertNil(result.wrapOffset(at: 7), language.rawValue)
            XCTAssertEqual(result.wrapOffset(at: 8), 2, language.rawValue)
            XCTAssertNil(result.wrapOffset(at: 9), language.rawValue) // SQL line
            XCTAssertNil(result.wrapOffset(at: 10), language.rawValue)
            XCTAssertNil(result.wrapOffset(at: 12), language.rawValue) // template_substitution
        }
    }

    // MARK: Python & Starlark

    func testPythonAndStarlarkCommentsAndDocstrings() async throws {
        let python = """
        # Top comment explaining why this module parses patches incrementally without allocating copies.
        def build_report(name):
            \"\"\"
            Generates a human-readable summary explaining every change discovered during validation.
            \"\"\"
            query = \"\"\"
            SELECT name, status
            FROM builds
            WHERE status = 'failed'
            \"\"\"
            x = 1  # Trailing comment must not wrap on a mixed code line.
            return f\"\"\"
            Hello {name}, this f-string line contains an interpolation expression and must not wrap.
            \"\"\"
        """
        let pyResult = try await highlight(python, .python)
        XCTAssertEqual(pyResult.wrapOffset(at: 1), 2) // "# "
        XCTAssertNil(pyResult.wrapOffset(at: 3))
        XCTAssertEqual(pyResult.wrapOffset(at: 4), 4)
        XCTAssertNil(pyResult.wrapOffset(at: 5))
        XCTAssertNil(pyResult.wrapOffset(at: 7))
        XCTAssertNil(pyResult.wrapOffset(at: 8))
        XCTAssertNil(pyResult.wrapOffset(at: 9))
        XCTAssertNil(pyResult.wrapOffset(at: 11))
        XCTAssertNil(pyResult.wrapOffset(at: 13))

        let starlark = """
        # Macro comment explaining how each generated target avoids duplicate source compilation.
        def my_rule(name):
            \"\"\"
            Declares a library target with minimal package visibility for downstream consumers.
            \"\"\"
            pass  # Trailing comment on a mixed line must not wrap.
        """
        let starResult = try await highlight(starlark, .starlark)
        XCTAssertEqual(starResult.wrapOffset(at: 1), 2)
        XCTAssertNil(starResult.wrapOffset(at: 3))
        XCTAssertEqual(starResult.wrapOffset(at: 4), 4)
        XCTAssertNil(starResult.wrapOffset(at: 6))
    }

    // MARK: YAML

    func testYAMLCommentsAndBlockScalars() async throws {
        let yaml = """
        # Configuration comment explaining why retries wait longer after each gateway failure.
        description: |
          This deployment runs a canary worker before shifting production traffic across the cluster.
        enabled: true # Trailing inline comment must not wrap on a mixed YAML line.
        script: |
          echo "hello" && exit 0;
        """
        let result = try await highlight(yaml, .yaml)
        XCTAssertEqual(result.wrapOffset(at: 1), 2)
        XCTAssertNil(result.wrapOffset(at: 2))
        XCTAssertEqual(result.wrapOffset(at: 3), 2)
        XCTAssertNil(result.wrapOffset(at: 4))
        XCTAssertNil(result.wrapOffset(at: 6))
    }

    func testYAMLAndStarlarkShellScriptsDoNotWrapProseLookingCommandLines() async throws {
        let yaml = """
        run: |
          #!/bin/bash
          set -euo pipefail
          echo "Building the release bundle for all supported targets now"
          echo "Packaging the artifacts into the output directory for upload"
        """
        let yamlResult = try await highlight(yaml, .yaml)
        for lineNumber in 1...yaml.components(separatedBy: "\n").count {
            XCTAssertNil(yamlResult.wrapOffset(at: lineNumber),
                         "YAML script line \(lineNumber) must not wrap")
        }

        let starlark = """
        native.genrule(
            name = "bundle",
            cmd = \"\"\"
        echo "Building the release bundle for all supported targets now"
        echo "Uploading the completed package to the release bucket afterwards"
        \"\"\",
        )
        """
        let starResult = try await highlight(starlark, .starlark)
        for lineNumber in 1...starlark.components(separatedBy: "\n").count {
            XCTAssertNil(starResult.wrapOffset(at: lineNumber),
                         "Starlark script line \(lineNumber) must not wrap")
        }
    }

    func testYAMLBlockScalarFinalQuotedLineIsStillInspectedAsScript() async throws {
        let single = """
        run: |
          echo "Building the release bundle for all supported targets now"
        """
        let singleResult = try await highlight(single, .yaml)
        for lineNumber in 1...single.components(separatedBy: "\n").count {
            XCTAssertNil(singleResult.wrapOffset(at: lineNumber),
                         "YAML block scalar line \(lineNumber) must not wrap")
        }

        let multiple = """
        run: |
          ./build.sh
          echo "Building the release bundle for all supported targets now"
        """
        let multipleResult = try await highlight(multiple, .yaml)
        for lineNumber in 1...multiple.components(separatedBy: "\n").count {
            XCTAssertNil(multipleResult.wrapOffset(at: lineNumber),
                         "YAML script line \(lineNumber) must not wrap")
        }
    }

    func testStarlarkCommandSharingClosingDelimiterRowDoesNotWrap() async throws {
        let starlark = """
        native.genrule(
            name = "bundle",
            cmd = \"\"\"
        true
        echo Building the release bundle for all supported targets now\"\"\",
        )
        """
        let result = try await highlight(starlark, .starlark)
        for lineNumber in 1...starlark.components(separatedBy: "\n").count {
            XCTAssertNil(result.wrapOffset(at: lineNumber),
                         "Starlark script line \(lineNumber) must not wrap")
        }
    }

    func testTypeScriptTemplateProseWrapsAlongsideSubstitution() async throws {
        let source = """
        const instructions = `
          Please review the generated release notes carefully before publishing them to the main channel.
          The value ${user.displayName} appears inside a template substitution and must not wrap.
        `;
        """
        for language in [HighlightLanguage.typeScript, .tsx] {
            let result = try await highlight(source, language)
            XCTAssertEqual(result.wrapOffset(at: 2), 2, language.rawValue)
            XCTAssertNil(result.wrapOffset(at: 3), language.rawValue)
        }
    }

    func testDocstringDollarAmountAndAmbiguousCommandsStillWrap() async throws {
        let python = """
        def cost():
            \"\"\"
            The migration costs $5 per worker and the total scales with the candidate pool size.
            \"\"\"
        def _check_spot_spillover_workers():
            \"\"\"
            Verifies that spot workers never spill over onto capacity reserved for other pools.
            declare its tier, reject previous claims before scheduling the next task
            make sure the scheduler retires idle workers before capacity shrinks
            source of truth for the worker inventory remains the coordinator table
            \"\"\"
        """
        let result = try await highlight(python, .python)
        XCTAssertEqual(result.wrapOffset(at: 3), 4)
        XCTAssertEqual(result.wrapOffset(at: 7), 4)
        XCTAssertEqual(result.wrapOffset(at: 8), 4)
        XCTAssertEqual(result.wrapOffset(at: 9), 4)
    }

    func testPythonAndStarlarkDocstringDelimiterProseWraps() async throws {
        let python = """
        def build_report(name):
            \"\"\"Long summary sentence explaining how the recovery procedure preserves every original source line.
            A second paragraph continues the explanation for reviewers who have not seen the surrounding code.
            Closing sentence that finishes the summary on the same line as the delimiter.\"\"\"
            notes = \"\"\"Long summary sentence explaining how the recovery procedure preserves every original source line.
            A second paragraph continues the explanation for reviewers who have not seen the surrounding code.
            \"\"\"
        """
        let pyResult = try await highlight(python, .python)
        XCTAssertEqual(pyResult.wrapOffset(at: 2), 7, "Opening delimiter plus indent, then prose")
        XCTAssertEqual(pyResult.wrapOffset(at: 3), 4)
        XCTAssertEqual(pyResult.wrapOffset(at: 4), 4, "Closing delimiter line prose")
        XCTAssertNil(pyResult.wrapOffset(at: 5), "Assignment opener must not wrap")
        XCTAssertEqual(pyResult.wrapOffset(at: 6), 4)
        XCTAssertNil(pyResult.wrapOffset(at: 7))

        let starlark = """
        def my_rule(name):
            \"\"\"Declares a library target with minimal package visibility for downstream consumers who review the change.
            Closing sentence that finishes the summary on the same line as the delimiter.\"\"\"
            pass
        """
        let starResult = try await highlight(starlark, .starlark)
        XCTAssertEqual(starResult.wrapOffset(at: 2), 7)
        XCTAssertEqual(starResult.wrapOffset(at: 3), 4)
    }

    // MARK: Proto

    func testProtoCommentsAndMixedLines() async throws {
        let proto = """
        // Service description explaining how clients stream updates without losing sequence numbers.
        syntax = "proto3";
        /*
         * Block comment explaining compatibility rules when adding optional fields to messages.
         */
        message Card {
          string id = 1; // Trailing comment must not wrap on a mixed proto line.
        }
        """
        let result = try await highlight(proto, .proto)
        XCTAssertEqual(result.wrapOffset(at: 1), 3)
        XCTAssertNil(result.wrapOffset(at: 2))
        XCTAssertEqual(result.wrapOffset(at: 4), 3)
        XCTAssertNil(result.wrapOffset(at: 7))
    }

    // MARK: Hunk starting mid-string & fallback without contents

    func testHunkStartingMidStringWrapsOnlyWithFullContents() async throws {
        let oldFile = #"""
        let prompt = """
            First paragraph of a long multi-line Swift string that explains how the viewer behaves.

            Second paragraph that stays unchanged so the hunk starts right inside the string literal.

            Third paragraph that will be modified below in the patch without any triple quote visible.
            """
        """#
        let newFile = oldFile.replacingOccurrences(
            of: "modified below in the patch",
            with: "updated inside the patch with an even longer explanatory sentence for reviewers"
        )
        let document = DiffDocument(files: [
            DiffFileInput(oldPath: "Prompt.swift", newPath: "Prompt.swift", status: .modified,
                          source: .contents(old: Data(oldFile.utf8), new: Data(newFile.utf8))),
        ])
        let full = try await DiffHighlighter().highlights(
            document: document, file: document.files[0].id,
            oldContents: Data(oldFile.utf8), newContents: Data(newFile.utf8), language: "swift"
        )
        XCTAssertEqual(full.newStatus, .highlighted)
        XCTAssertEqual(full.newFile?.wrapOffset(at: 6), 4, "Mid-string line wraps with whole-file parse")

        let hunkOnly = try await DiffHighlighter().highlights(
            document: document, file: document.files[0].id,
            oldContents: nil, newContents: nil, language: "swift"
        )
        XCTAssertEqual(hunkOnly.newStatus, .missing)
        XCTAssertNil(hunkOnly.newFile, "No full contents means no wrap info")
    }

    func testMultilineStringMatrixWithMidStringHunks() async throws {
        let prose = "This paragraph explains why reviewers should inspect the recovery procedure before continuing."
        let code = "let result = compute_value(alpha: 1, beta: 2);"
        let table = "| Column One | Column Two | Column Three |"
        let cases: [(HighlightLanguage, String, String, String, Int)] = [
            (.rust, "rs", "let prompt = r#\"", "\"#;", 4),
            (.swift, "swift", "let prompt = \"\"\"", "\"\"\"", 4),
            (.typeScript, "ts", "const prompt = `", "`;", 4),
            (.tsx, "tsx", "const prompt = `", "`;", 4),
            (.python, "py", "prompt = \"\"\"", "\"\"\"", 4),
            (.starlark, "bzl", "prompt = \"\"\"", "\"\"\"", 4),
            (.yaml, "yaml", "prompt: |", "", 4),
        ]
        for (language, ext, opener, closer, indent) in cases {
            let padding = String(repeating: " ", count: indent)
            let lines = [opener, padding + prose, "", padding + code, padding + table, "",
                         padding + prose, padding + prose, padding + prose,
                         padding + prose, padding + prose, padding + prose, closer]
            let old = lines.joined(separator: "\n") + "\n"
            var changed = lines
            changed[8] = padding + prose + " The updated wording makes this requirement clearer."
            let new = changed.joined(separator: "\n") + "\n"
            let highlighted = try await highlight(new, language)
            XCTAssertEqual(highlighted.wrapOffset(at: 2), indent, language.rawValue)
            XCTAssertNil(highlighted.wrapOffset(at: 4), language.rawValue + " code")
            XCTAssertNil(highlighted.wrapOffset(at: 5), language.rawValue + " table")
            // Deliberately supply only a hunk in the middle, with no delimiters.
            let patch = "diff --git a/prompt.\(ext) b/prompt.\(ext)\n--- a/prompt.\(ext)\n+++ b/prompt.\(ext)\n@@ -9 +9 @@\n-\(lines[8])\n+\(changed[8])\n"
            let document = DiffDocument(patch: Data(patch.utf8))
            let file = try XCTUnwrap(document.files.first)
            let full = try await DiffHighlighter().highlights(
                document: document, file: file.id, oldContents: Data(old.utf8),
                newContents: Data(new.utf8), language: language.rawValue)
            XCTAssertEqual(full.newFile?.wrapOffset(at: 9), indent, language.rawValue)
            let partial = try await DiffHighlighter().highlights(
                document: document, file: file.id, oldContents: nil, newContents: nil,
                language: language.rawValue)
            XCTAssertNil(partial.newFile?.wrapOffset(at: 9), language.rawValue)
        }
    }

    func testAdditionalExtensionAliasesParseAndWrapProse() async throws {
        for ext in ["mts", "cts", "mjs", "cjs", "pyi", "star"] {
            let language = try XCTUnwrap(HighlightLanguage(name: ext))
            let marker = language == .python || language == .starlark ? "#" : "//"
            let source = marker + " This sentence explains how the recovery procedure preserves every original source line."
            let result = try await highlight(source, language)
            XCTAssertNotNil(result.wrapOffset(at: 1), ext)
            XCTAssertNotNil(DiffSourceLanguage(path: "source." + ext), ext)
        }
    }

    func testSQLBeginningOnOpeningLineAndCaseInsensitiveStrings() async throws {
        let source = """
        let trigger = r#"CREATE TRIGGER {closed}
        AFTER UPDATE OF status ON operator_questions
        WHEN OLD.status = 'open' AND NEW.status <> 'open'
        BEGIN
            UPDATE records SET active = false WHERE id = NEW.id;
        END"#;
        let lower = r#"
        select id, title, description from records where active = true
        "#;
        let mixed = r#"
        SeLeCt id, title, description FrOm records WhErE active = true
        "#;
        let prose = r#"
        With the new layout every reviewer can follow the explanation without scrolling sideways.
        Set the preferred font size before reviewing the documentation for this change.
        From the first paragraph readers should understand why this change was necessary.
        Update the explanation whenever the implementation changes during the review process.
        "#;
        // With the new layout every reviewer can follow the explanation without scrolling sideways.
        // Set the preferred font size before reviewing the documentation for this change.
        // From the first paragraph readers should understand why this change was necessary.
        // Update the explanation whenever the implementation changes during the review process.
        """
        let result = try await highlight(source, .rust)
        for number in [2, 3, 5, 8, 11] {
            XCTAssertNil(result.wrapOffset(at: number), "SQL line \(number)")
        }
        for number in 14...17 {
            XCTAssertNotNil(result.wrapOffset(at: number), "Prose string line \(number)")
        }
        for number in 19...22 {
            XCTAssertNotNil(result.wrapOffset(at: number), "Prose comment line \(number)")
        }
    }

    func testSQLFragmentsAndInsertOrIgnoreStringsDoNotWrap() async throws {
        let source = """
        let fragment = r#"
        FROM operator_questions q
        WHERE q.status IN ('open', 'answered')
          AND q.id NOT LIKE 'oq_prom_%'
          AND t.deleted_at IS NULL AND t.status IN ('in_review', 'blocked')
        "#;
        let insert = r#"
        INSERT OR IGNORE INTO review_notes (summary) VALUES
          ('the recovery procedure keeps every original attempt identifier for later review')
        "#;
        """
        let result = try await highlight(source, .rust)
        for number in 1...source.components(separatedBy: "\n").count {
            XCTAssertNil(result.wrapOffset(at: number), "SQL line \(number)")
        }
    }

    func testOversizedOrErrorLinesDoNotWrap() async throws {
        let bad = "func broken( { // This comment sits inside a broken syntax construct and should not wrap.\n"
        let badResult = try await highlight(bad, .swift)
        XCTAssertNil(badResult.wrapOffset(at: 1))

        let tooLarge = Data(repeating: 0x20, count: FullFileHighlighter.maximumContentBytes + 1)
        do {
            _ = try await highlighter.highlight(contents: tooLarge, language: .swift)
            XCTFail("Expected tooLarge")
        } catch let error as HighlightError {
            XCTAssertEqual(String(describing: error), "tooLarge")
        }
    }

    func testProseHeuristicRejectsCodeTablesAndDiagrams() {
        XCTAssertTrue(ProseWrapping.isProseLine("This sentence reads cleanly as ordinary prose inside a comment."))
        XCTAssertTrue(ProseWrapping.isProseLine("Use `DiffLineWrapping` when deciding whether a file can wrap."))
        XCTAssertTrue(ProseWrapping.isProseLine("`openrouter` shares default to 0 so stored older payloads still decode."))
        XCTAssertFalse(ProseWrapping.isProseLine("let result = computeValue(alpha: 1, beta: 2);"))
        XCTAssertFalse(ProseWrapping.isProseLine("SELECT id, name FROM users WHERE active = true"))
        XCTAssertFalse(ProseWrapping.isProseLine("\"description\": \"Long text inside a JSON property\""))
        XCTAssertFalse(ProseWrapping.isProseLine("| Column One | Column Two | Column Three |"))
        XCTAssertFalse(ProseWrapping.isProseLine("+-------------+-------------+"))
        XCTAssertFalse(ProseWrapping.isProseLine("alpha       beta       gamma       delta"))
        XCTAssertFalse(ProseWrapping.isProseLine("https://example.com/very/long/path/without/any/spaces/at/all"))
        XCTAssertFalse(ProseWrapping.isProseLine("```rust"))
    }
}
