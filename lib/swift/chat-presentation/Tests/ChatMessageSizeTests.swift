import BossChatPresentation
import XCTest

final class ChatMessageSizeTests: XCTestCase {
    func testAutomaticByteThresholdBoundary() {
        let atLimit = String(repeating: "x", count: ChatMessageSize.automaticByteThreshold)
        let overLimit = atLimit + "y"
        XCTAssertEqual(atLimit.utf8.count, 1536)
        XCTAssertFalse(ChatMessageSize.isLarge(atLimit, kind: .automatic))
        XCTAssertTrue(ChatMessageSize.isLarge(overLimit, kind: .automatic))
        XCTAssertFalse(ChatMessageSize.isLarge(overLimit, kind: .conversational))
    }

    func testAutomaticLineThresholdBoundary() {
        let atLimit = (1...ChatMessageSize.automaticLineThreshold)
            .map { "Short line \($0)" }
            .joined(separator: "\n")
        let overLimit = (1...(ChatMessageSize.automaticLineThreshold + 1))
            .map { "Short line \($0)" }
            .joined(separator: "\n")
        XCTAssertLessThan(overLimit.utf8.count, ChatMessageSize.automaticByteThreshold)
        XCTAssertFalse(ChatMessageSize.isLarge(atLimit, kind: .automatic))
        XCTAssertTrue(ChatMessageSize.isLarge(overLimit, kind: .automatic))
        XCTAssertFalse(ChatMessageSize.isLarge(overLimit, kind: .conversational))
    }

    func testConversationalByteAndLineThresholdBoundaries() {
        let atBytes = String(repeating: "a", count: ChatMessageSize.conversationalByteThreshold)
        XCTAssertFalse(ChatMessageSize.isLarge(atBytes, kind: .conversational))
        XCTAssertTrue(ChatMessageSize.isLarge(atBytes + "b", kind: .conversational))

        let atLines = (1...ChatMessageSize.conversationalLineThreshold)
            .map { "Line \($0)" }
            .joined(separator: "\n")
        let overLines = (1...(ChatMessageSize.conversationalLineThreshold + 1))
            .map { "Line \($0)" }
            .joined(separator: "\n")
        XCTAssertEqual(ChatMessageSize.countLines(in: atLines), 300)
        XCTAssertFalse(ChatMessageSize.isLarge(atLines, kind: .conversational))
        XCTAssertTrue(ChatMessageSize.isLarge(overLines, kind: .conversational))
    }

    func testEightKilobyteHandoffIsAutomaticOnly() {
        let handoff = eightKilobyteHandoff()
        XCTAssertGreaterThan(handoff.utf8.count, 7 * 1024)
        XCTAssertLessThan(handoff.utf8.count, ChatMessageSize.conversationalByteThreshold)
        XCTAssertTrue(ChatMessageSize.isLarge(handoff, kind: .automatic))
        XCTAssertFalse(ChatMessageSize.isLarge(handoff, kind: .conversational))
        XCTAssertEqual(ChatMessageSize.extractTitle(from: handoff), "Handoff updated")
    }

    func testUnicodeAndCRLFLineCount() {
        XCTAssertTrue(ChatMessageSize.isLarge(String(repeating: "🦊", count: 5000), kind: .conversational))
        XCTAssertTrue(ChatMessageSize.isLarge(String(repeating: "🦊", count: 5000), kind: .automatic))
        XCTAssertEqual(ChatMessageSize.countLines(in: "a\r\nb\rc\nd"), 4)
        XCTAssertEqual(ChatMessageSize.countLines(in: ""), 0)
    }

    func testKnownTitlesSessionBriefAndHandoffUpdated() {
        let body = "\n" + String(repeating: "Detailed context paragraph for coordinator session.\n", count: 40)

        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "[Boss coordinator session start: automatic handoff brief from the engine]\n\nHANDOFF PRESENT"
                    + "\n--- handoff begins ---\n## World state\n" + body),
            "Session brief"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "[Boss background coordinator session start: automatic brief from the engine]" + body),
            "Session brief"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "**Session-start brief for this rotation**" + body),
            "Session brief"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "Session-start brief: loaded from the previous coordinator" + body),
            "Session brief"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "[Boss handoff update write_id=hw_77 from=main]\nAnother coordinator updated handoff:\n--- handoff begins ---\n# Embedded title"
                    + body),
            "Handoff updated"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "[Updated interactive coordinator handoff (written 2m ago)]" + body),
            "Handoff updated"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "[Interactive coordinator handoff written by background]" + body),
            "Handoff updated"
        )
    }

    func testFirstHeadingTitleAndFallback() {
        let body = "\n" + String(repeating: "Detailed context paragraph for coordinator session.\n", count: 40)

        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "Introductory line\n\n### **Release** `verification` checklist ###" + body),
            "Release verification checklist"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "```bash\n# shell comment inside fence\necho ok\n```\n## Post-fence heading" + body),
            "Post-fence heading"
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(from: "```python\n# not a markdown heading\n```" + body),
            ChatMessageSize.fallbackTitle
        )
        XCTAssertEqual(
            ChatMessageSize.extractTitle(
                from: "Plain automatic payload with no recognized header and no ATX heading." + body),
            "Full message"
        )
        XCTAssertLessThanOrEqual(
            ChatMessageSize.extractTitle(from: "# " + String(repeating: "heading ", count: 40)).count,
            ChatMessageSize.maxTitleLength
        )
    }

    private func eightKilobyteHandoff() -> String {
        let header = """
        [Boss handoff update write_id=hw_8k from=main]
        Another coordinator instance (main) updated `coordinator.handoff`. Treat this as the current operator-stated handoff:
        --- handoff begins ---
        ## Current session handoff

        """
        var body = ""
        var index = 1
        while header.utf8.count + body.utf8.count < 8 * 1024 {
            body += "- Handoff bullet \(index): active branch status and verification notes for the current session.\n"
            index += 1
        }
        return header + body + "--- handoff ends ---\n"
    }
}
