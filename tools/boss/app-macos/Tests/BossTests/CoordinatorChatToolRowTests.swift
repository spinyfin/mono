import XCTest
@testable import Boss

final class CoordinatorChatToolRowTests: XCTestCase {
    private func makeTool(
        status: CoordinatorChatToolStatus = .completed,
        title: String = "ls -l",
        kind: CoordinatorChatToolKind = .execute,
        input: String? = nil,
        output: String? = nil,
        nonExecutionKind: String? = nil,
        blockedByAutoMode: Bool = false,
        parent: String? = nil,
        name: String? = "Bash"
    ) -> CoordinatorChatToolCallItem {
        CoordinatorChatToolCallItem(
            toolCallId: "toolu_1",
            blockedByAutoMode: blockedByAutoMode,
            status: status,
            title: title,
            toolKind: kind,
            input: input,
            nonExecutionKind: nonExecutionKind,
            output: output,
            parentToolCallId: parent,
            toolName: name
        )
    }

    func testLightweightDescriptionsMatchFullPresentationWithLargePayloads() {
        let payload = String(repeating: "Tool output line with a long body.\n", count: 300)
        let calls = (0..<600).map { index in
            makeTool(status: index.isMultiple(of: 2) ? .completed : .pending,
                     title: "command \(index)", input: payload, output: payload,
                     nonExecutionKind: index.isMultiple(of: 3) ? "user-rejected" : nil)
        }
        func measureDescriptions(_ describe: (CoordinatorChatToolCallItem) -> String) -> (String, TimeInterval) {
            let start = Date()
            var result = ""
            for _ in 0..<10 { result = calls.map(describe).joined(separator: "; ") }
            return (result, Date().timeIntervalSince(start))
        }
        let full = measureDescriptions {
            let value = CoordinatorChatToolPresentation($0)
            return "\(value.title), \(value.statusLabel)"
        }
        let light = measureDescriptions {
            let value = CoordinatorChatToolHeading($0)
            return "\(value.title), \(value.statusLabel)"
        }
        XCTAssertEqual(light.0, full.0)
        print("Tool descriptions, 10 x 600 calls, same payloads: full=\(full.1)s heading=\(light.1)s")
    }

    // MARK: - Status

    func testEachStatusHasItsOwnLabelIconAndTone() {
        let cases: [(CoordinatorChatToolStatus, String, CoordinatorChatToolTone, Bool)] = [
            (.pending, "pending", .neutral, false),
            (.inProgress, "running", .active, true),
            (.completed, "completed", .success, false),
            (.failed, "failed", .failure, false),
            (.unknown, "unknown", .neutral, false),
        ]
        var icons = Set<String>()
        for (status, label, tone, running) in cases {
            let presentation = CoordinatorChatToolPresentation(makeTool(status: status))
            XCTAssertEqual(presentation.statusLabel, label)
            XCTAssertEqual(presentation.tone, tone, label)
            XCTAssertEqual(presentation.isRunning, running, label)
            XCTAssertNil(presentation.notRunLabel, label)
            icons.insert(presentation.statusIcon)
        }
        XCTAssertEqual(icons.count, cases.count, "each status has its own icon")
    }

    func testOnlyAnInProgressCallShowsTheRunningIndicator() {
        for status in [CoordinatorChatToolStatus.pending, .completed, .failed, .unknown] {
            XCTAssertFalse(CoordinatorChatToolPresentation(makeTool(status: status)).isRunning)
        }
        XCTAssertTrue(CoordinatorChatToolPresentation(makeTool(status: .inProgress)).isRunning)
    }

    func testTitleAndKindComeFromTheItem() {
        let presentation = CoordinatorChatToolPresentation(makeTool(title: "  Read CLAUDE.md ", kind: .read))
        XCTAssertEqual(presentation.title, "Read CLAUDE.md")
        XCTAssertEqual(presentation.kindLabel, "read")
        XCTAssertEqual(presentation.kindIcon, "doc.text")
    }

    func testBlankTitleFallsBackToToolNameThenKind() {
        XCTAssertEqual(CoordinatorChatToolPresentation(makeTool(title: " ", name: "Grep")).title, "Grep")
        XCTAssertEqual(CoordinatorChatToolPresentation(makeTool(title: "", kind: .fetch, name: nil)).title, "fetch")
    }

    func testNestedToolCallIsMarkedNested() {
        XCTAssertTrue(CoordinatorChatToolPresentation(makeTool(parent: "toolu_0")).isNested)
        XCTAssertFalse(CoordinatorChatToolPresentation(makeTool()).isNested)
    }

    // MARK: - Not run

    func testNonExecutionKindShowsANeutralNotRunLabelWithTheObservedValue() {
        let presentation = CoordinatorChatToolPresentation(makeTool(
            status: .failed,
            nonExecutionKind: "permission-rule"
        ))
        XCTAssertEqual(presentation.statusLabel, "not run")
        XCTAssertEqual(presentation.tone, .notRun)
        XCTAssertEqual(presentation.notRunLabel, "Not run · permission-rule")
        XCTAssertFalse(presentation.isRunning)
    }

    func testBlockedByAutoModeFlagDoesNotProduceAnAutoModeLabel() {
        // The classifier's denial shape was never captured, so the row does not
        // claim to recognise it: the heuristic flag changes nothing visible.
        let flagged = CoordinatorChatToolPresentation(makeTool(status: .failed, blockedByAutoMode: true))
        let plain = CoordinatorChatToolPresentation(makeTool(status: .failed))
        XCTAssertEqual(flagged, plain)
        for text in [flagged.statusLabel, flagged.notRunLabel ?? ""] {
            XCTAssertFalse(text.lowercased().contains("auto"), text)
        }
    }

    func testEmptyNonExecutionKindIsIgnored() {
        let presentation = CoordinatorChatToolPresentation(makeTool(status: .failed, nonExecutionKind: ""))
        XCTAssertNil(presentation.notRunLabel)
        XCTAssertEqual(presentation.statusLabel, "failed")
    }

    // MARK: - Input and output

    func testRowWithNoDetailsIsNotExpandable() {
        XCTAssertFalse(CoordinatorChatToolPresentation(makeTool(name: nil)).isExpandable)
        XCTAssertTrue(CoordinatorChatToolPresentation(makeTool(input: "{}", name: nil)).isExpandable)
        XCTAssertTrue(CoordinatorChatToolPresentation(makeTool(output: "ok", name: nil)).isExpandable)
        XCTAssertTrue(CoordinatorChatToolPresentation(makeTool(name: "Bash")).isExpandable)
    }

    func testEmptyInputAndOutputAreDropped() {
        let presentation = CoordinatorChatToolPresentation(makeTool(input: "", output: ""))
        XCTAssertNil(presentation.input)
        XCTAssertNil(presentation.output)
    }

    func testUntruncatedTextHasNoMarker() {
        let text = CoordinatorChatBoundedText("```\nhello\n```")
        XCTAssertEqual(text.body, "```\nhello\n```")
        XCTAssertNil(text.truncationNote)
        XCTAssertTrue(text.isFencedMarkdown)
    }

    func testEngineTruncationMarkerIsSplitOffTheBody() {
        let text = CoordinatorChatBoundedText(
            "```\nline one\nline two\n```\n… truncated: 2000 of 48211 characters shown"
        )
        XCTAssertEqual(text.body, "```\nline one\nline two\n```")
        XCTAssertEqual(text.truncationNote, "truncated: 2000 of 48211 characters shown")
        XCTAssertTrue(text.isFencedMarkdown)
    }

    func testTruncationMarkerOnPlainInputIsSplitToo() {
        let text = CoordinatorChatBoundedText("{\"command\":\"echo\"}\n… truncated: 10 of 99 characters shown")
        XCTAssertEqual(text.body, "{\"command\":\"echo\"}")
        XCTAssertEqual(text.truncationNote, "truncated: 10 of 99 characters shown")
        XCTAssertFalse(text.isFencedMarkdown)
    }

    func testMarkerLookalikeInTheMiddleOfTheBodyIsNotSplit() {
        let source = "before\n… truncated: 1 of 2 characters shown\nafter"
        let text = CoordinatorChatBoundedText(source)
        XCTAssertEqual(text.body, source)
        XCTAssertNil(text.truncationNote)
    }

    func testMarkerOnlyTextHasAnEmptyBody() {
        let text = CoordinatorChatBoundedText("… truncated: 0 of 500 characters shown")
        XCTAssertEqual(text.body, "")
        XCTAssertEqual(text.truncationNote, "truncated: 0 of 500 characters shown")
    }

    func testPresentationKeepsTheMarkerOnOutputNotInput() {
        let presentation = CoordinatorChatToolPresentation(makeTool(
            input: "{\"a\":1}",
            output: "```\nx\n```\n… truncated: 1 of 9 characters shown"
        ))
        XCTAssertNil(presentation.input?.truncationNote)
        XCTAssertEqual(presentation.output?.truncationNote, "truncated: 1 of 9 characters shown")
    }

    // MARK: - Routing

    func testEveryToolKindHasAnIcon() {
        let kinds: [CoordinatorChatToolKind] = [
            .read, .edit, .delete, .move, .search, .execute, .think, .fetch, .switchMode, .other,
        ]
        XCTAssertEqual(Set(kinds.map(CoordinatorChatToolPresentation.icon(for:))).count, kinds.count)
    }

    @MainActor
    func testRowEqualityTracksPermissionAnswerAndAvailability() {
        let item = CoordinatorChatItem(
            id: "perm-1", seq: 1, updatedSeq: 1, tsMs: 1,
            kind: .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: "0", options: [], resolution: .pending,
                title: "ls", toolKind: .execute, input: nil, toolCallId: nil
            ))
        )
        let base = CoordinatorChatItemRow(item: item)
        let sending = CoordinatorChatItemRow(
            item: item,
            permissionAnswer: .sending(optionId: "allow-once")
        )
        let available = CoordinatorChatItemRow(item: item, canAnswerPermission: true)
        XCTAssertTrue(base == CoordinatorChatItemRow(item: item))
        XCTAssertFalse(base == sending)
        XCTAssertFalse(base == available)
    }

    @MainActor
    func testNonPermissionRowEqualityIgnoresCanAnswerPermission() {
        let item = CoordinatorChatItem(
            id: "tool-1", seq: 1, updatedSeq: 1, tsMs: 1,
            kind: .toolCall(makeTool())
        )
        let disabled = CoordinatorChatItemRow(item: item, canAnswerPermission: false)
        let enabled = CoordinatorChatItemRow(item: item, canAnswerPermission: true)
        XCTAssertTrue(disabled == enabled)
    }
}
