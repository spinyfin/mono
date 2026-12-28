import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatLargeMessageTests: XCTestCase {
    func testOpenedPeerPreservesLiteralMarkupAndLineBreaks() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let text = "# literal heading\n<tag>literal payload</tag>\n*asterisks* and _underscores_\n" +
                String(repeating: "{\"key\": \"value\"}\n", count: 100)
            let item = makeMessageItem(id: "literal-peer", seq: 1, role: .peer, text: text)
            let hosted = hostedRow(CoordinatorChatItemRow(item: item))
            defer { hosted.window.orderOut(nil) }
            let toggle = try XCTUnwrap(findToggleElement(in: hosted.hosting))
            toggle.press()
            settle(hosted.hosting)
            XCTAssertTrue(visibleText(in: hosted.hosting).contains(text),
                "Opening a peer report must preserve its exact text, including markup and single newlines")
        }
    }

    func testByteThresholdBoundary() {
        let atLimit = String(repeating: "a", count: CoordinatorChatLargeMessagePresentation.byteThreshold)
        let atPresentation = CoordinatorChatLargeMessagePresentation(text: atLimit)
        XCTAssertFalse(atPresentation.isCollapsible)
        XCTAssertEqual(atPresentation.previewText, atLimit)

        let overLimit = String(repeating: "a", count: CoordinatorChatLargeMessagePresentation.byteThreshold + 1)
        let overPresentation = CoordinatorChatLargeMessagePresentation(text: overLimit)
        XCTAssertTrue(overPresentation.isCollapsible)
        XCTAssertEqual(overPresentation.expandLabel, "Show full message (16 KB)")
        XCTAssertLessThanOrEqual(overPresentation.previewText.utf8.count, CoordinatorChatLargeMessagePresentation.previewByteLimit)
    }

    func testLineThresholdBoundary() {
        let atLimit = (1...CoordinatorChatLargeMessagePresentation.lineThreshold)
            .map { "Line \($0)" }
            .joined(separator: "\n")
        let atPresentation = CoordinatorChatLargeMessagePresentation(text: atLimit)
        XCTAssertEqual(atPresentation.lineCount, CoordinatorChatLargeMessagePresentation.lineThreshold)
        XCTAssertFalse(atPresentation.isCollapsible)

        let overLimit = (1...(CoordinatorChatLargeMessagePresentation.lineThreshold + 1))
            .map { "Line \($0)" }
            .joined(separator: "\n")
        let overPresentation = CoordinatorChatLargeMessagePresentation(text: overLimit)
        XCTAssertEqual(overPresentation.lineCount, CoordinatorChatLargeMessagePresentation.lineThreshold + 1)
        XCTAssertTrue(overPresentation.isCollapsible)
        XCTAssertEqual(overPresentation.expandLabel, "Show full message (3 KB)")
    }

    func testCollapsedPreviewShowsFirst40LinesAndOmitsTail() {
        let lines = (1...350).map { "Line \($0): coordinator status entry" }
        let text = lines.joined(separator: "\n")
        let presentation = CoordinatorChatLargeMessagePresentation(text: text)

        XCTAssertTrue(presentation.isCollapsible)
        let previewLines = presentation.previewText.split(separator: "\n", omittingEmptySubsequences: false)
        XCTAssertEqual(previewLines.count, CoordinatorChatLargeMessagePresentation.previewLineLimit)
        XCTAssertEqual(String(previewLines.first ?? ""), "Line 1: coordinator status entry")
        XCTAssertEqual(String(previewLines.last ?? ""), "Line 40: coordinator status entry")
        XCTAssertFalse(presentation.previewText.contains("Line 41:"))
        XCTAssertFalse(presentation.previewText.contains("Line 350:"))
    }

    func testCRLFLinesRespect40LinePreviewLimitAndTrim() {
        // 320 short CRLF lines (< 16 KB, > 300 lines) with trailing blank CRLF lines before line 40.
        var lines = (1...320).map { "L\($0)" }
        lines[38] = ""
        lines[39] = ""
        let text = lines.joined(separator: "\r\n")
        XCTAssertLessThan(text.utf8.count, CoordinatorChatLargeMessagePresentation.byteThreshold)

        let presentation = CoordinatorChatLargeMessagePresentation(text: text)
        XCTAssertEqual(presentation.lineCount, 320)
        XCTAssertTrue(presentation.isCollapsible)

        let previewLines = presentation.previewText.split(whereSeparator: \.isNewline)
        XCTAssertEqual(previewLines.count, 38)
        XCTAssertEqual(String(previewLines.first ?? ""), "L1")
        XCTAssertEqual(String(previewLines.last ?? ""), "L38")
        XCTAssertFalse(presentation.previewText.contains("L41"))
        XCTAssertFalse(presentation.previewText.contains("L320"))
        XCTAssertFalse(presentation.previewText.last?.isNewline == true)

        // Exact 40 non-empty CRLF lines with no trailing blank lines.
        let denseCRLF = (1...320).map { "Row\($0)" }.joined(separator: "\r\n")
        let densePresentation = CoordinatorChatLargeMessagePresentation(text: denseCRLF)
        let densePreviewLines = densePresentation.previewText.split(whereSeparator: \.isNewline)
        XCTAssertEqual(densePreviewLines.count, CoordinatorChatLargeMessagePresentation.previewLineLimit)
        XCTAssertEqual(String(densePreviewLines.last ?? ""), "Row40")
        XCTAssertFalse(densePresentation.previewText.contains("Row41"))

        // CRLF text that hits the 4 KB previewByteLimit before 40 lines breaks cleanly on CRLF.
        let longLinesCRLF = (1...100).map { "Line\($0)_" + String(repeating: "x", count: 300) }
            .joined(separator: "\r\n")
        let boundedPresentation = CoordinatorChatLargeMessagePresentation(text: longLinesCRLF)
        XCTAssertTrue(boundedPresentation.isCollapsible)
        XCTAssertLessThanOrEqual(
            boundedPresentation.previewText.utf8.count,
            CoordinatorChatLargeMessagePresentation.previewByteLimit
        )
        XCTAssertFalse(boundedPresentation.previewText.last?.isNewline == true)
        XCTAssertTrue(boundedPresentation.previewText.hasSuffix(String(repeating: "x", count: 300)))
    }

    func testSingleLongLineOverByteThresholdIsBoundedInPreview() {
        let text = String(repeating: "word ", count: 4000) // ~20 KB on 1 line
        let presentation = CoordinatorChatLargeMessagePresentation(text: text)

        XCTAssertTrue(presentation.isCollapsible)
        XCTAssertLessThanOrEqual(presentation.previewText.utf8.count, CoordinatorChatLargeMessagePresentation.previewByteLimit)
        XCTAssertFalse(presentation.previewText.isEmpty)
    }

    func testMultiByteUTF8DoesNotSplitScalarInPreview() {
        let text = String(repeating: "😀", count: 5000) // 20 KB UTF-8
        let presentation = CoordinatorChatLargeMessagePresentation(text: text)

        XCTAssertTrue(presentation.isCollapsible)
        XCTAssertLessThanOrEqual(presentation.previewText.utf8.count, CoordinatorChatLargeMessagePresentation.previewByteLimit)
        XCTAssertTrue(presentation.previewText.allSatisfy { $0 == "😀" })
    }

    func testNormalTrafficFixturesDoNotCollapseWhileSessionBriefDoes() {
        let performanceModel = CoordinatorChatPerformanceFixture.model()
        let items = performanceModel.transcriptItems
        let briefItem = items.first
        let otherItems = items.dropFirst()

        if case let .message(briefMessage) = briefItem?.kind {
            let presentation = CoordinatorChatLargeMessagePresentation(text: briefMessage.text, role: briefMessage.role)
            XCTAssertTrue(presentation.isCollapsible)
            XCTAssertTrue(presentation.isCompactAutomatic)
            XCTAssertEqual(presentation.title, "Coordinator session started")
            XCTAssertTrue(presentation.expandLabel.hasPrefix("Show full message ("))
        } else {
            XCTFail("Expected session brief message first in performance fixture")
        }

        for item in otherItems {
            if case let .message(msg) = item.kind {
                XCTAssertFalse(
                    CoordinatorChatLargeMessagePresentation(text: msg.text, role: msg.role).isCollapsible,
                    "Normal fixture message should not collapse: \(item.id)"
                )
            }
        }

        for item in BossCoordinatorChatSourceFixtures.items() {
            if case let .message(msg) = item.kind {
                XCTAssertFalse(CoordinatorChatLargeMessagePresentation(text: msg.text, role: msg.role).isCollapsible)
            }
        }
    }

    func testAutomaticRoleThresholdsLeaveOperatorAndCoordinatorUnaffected() {
        let shortAuto = "Your coordinator instructions changed since this session started. Re-read CLAUDE.md now."
        for role in [CoordinatorChatMessageRole.engine, .peer, .unknown] {
            let p = CoordinatorChatLargeMessagePresentation(text: shortAuto, role: role)
            XCTAssertFalse(p.isCollapsible, "\(role) short notice must remain inline")
            XCTAssertFalse(p.isCompactAutomatic)
        }

        // Exact automatic byte boundary (1,536 B on 1 line vs 1,537 B).
        let autoAtByteLimit = String(repeating: "x", count: CoordinatorChatLargeMessagePresentation.automaticByteThreshold)
        let autoOverByteLimit = autoAtByteLimit + "y"
        for role in [CoordinatorChatMessageRole.engine, .peer, .unknown] {
            XCTAssertFalse(CoordinatorChatLargeMessagePresentation(text: autoAtByteLimit, role: role).isCollapsible)
            let over = CoordinatorChatLargeMessagePresentation(text: autoOverByteLimit, role: role)
            XCTAssertTrue(over.isCollapsible)
            XCTAssertTrue(over.isCompactAutomatic)
            XCTAssertEqual(over.previewText, "")
            XCTAssertEqual(over.sizeLabel, "1.5 KB")
        }

        // Exact automatic line boundary (25 lines vs 26 lines, both well under 1.5 KB).
        let autoAtLineLimit = (1...CoordinatorChatLargeMessagePresentation.automaticLineThreshold)
            .map { "Short line \($0)" }
            .joined(separator: "\n")
        let autoOverLineLimit = (1...(CoordinatorChatLargeMessagePresentation.automaticLineThreshold + 1))
            .map { "Short line \($0)" }
            .joined(separator: "\n")
        for role in [CoordinatorChatMessageRole.engine, .peer, .unknown] {
            XCTAssertFalse(CoordinatorChatLargeMessagePresentation(text: autoAtLineLimit, role: role).isCollapsible)
            let over = CoordinatorChatLargeMessagePresentation(text: autoOverLineLimit, role: role)
            XCTAssertTrue(over.isCollapsible)
            XCTAssertTrue(over.isCompactAutomatic)
            XCTAssertEqual(over.previewText, "")
        }

        // A typical ~6 KB, 90-line handoff update collapses for engine/peer,
        // while operator and coordinator messages of the same text (and up to 16 KB / 300 lines) stay expanded.
        let handoffSizedText = "[Boss handoff update write_id=hw_42 from=main]\n"
            + (1...90).map { "- Handoff bullet \($0): active branch status and verification notes." }.joined(separator: "\n")
        XCTAssertGreaterThan(handoffSizedText.utf8.count, 4 * 1024)
        XCTAssertLessThan(handoffSizedText.utf8.count, CoordinatorChatLargeMessagePresentation.byteThreshold)

        for autoRole in [CoordinatorChatMessageRole.engine, .peer, .unknown] {
            let p = CoordinatorChatLargeMessagePresentation(text: handoffSizedText, role: autoRole)
            XCTAssertTrue(p.isCollapsible)
            XCTAssertTrue(p.isCompactAutomatic)
            XCTAssertEqual(p.title, "Handoff updated")
            XCTAssertEqual(p.previewText, "")
        }
        for conversationalRole in [CoordinatorChatMessageRole.operator, .coordinator] {
            let p = CoordinatorChatLargeMessagePresentation(text: handoffSizedText, role: conversationalRole)
            XCTAssertFalse(p.isCollapsible, "\(conversationalRole) must keep 16 KB / 300-line threshold")
            XCTAssertFalse(p.isCompactAutomatic)
        }
    }

    func testAutomaticMessageTitleExtractionAndFallback() {
        let body = "\n" + String(repeating: "Detailed context paragraph for coordinator session.\n", count: 40)

        let sessionBrief = "[Boss coordinator session start: automatic handoff brief from the engine]\n\nHANDOFF PRESENT"
            + "\n--- handoff begins ---\n## World state\n" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: sessionBrief, role: .engine).title,
            "Session brief"
        )

        let bgBrief = "[Boss background coordinator session start: automatic brief from the engine]" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: bgBrief, role: .engine).title,
            "Session brief"
        )

        let siblingHandoff = "[Boss handoff update write_id=hw_77 from=main]\nAnother coordinator updated handoff:\n--- handoff begins ---\n# Embedded title" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: siblingHandoff, role: .engine).title,
            "Handoff updated"
        )

        let bgHandoff = "[Updated interactive coordinator handoff (written 2m ago)]" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: bgHandoff, role: .engine).title,
            "Handoff updated"
        )

        let markdownHeading = "Introductory line\n\n### **Release** `verification` checklist ###" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: markdownHeading, role: .peer).title,
            "Release verification checklist"
        )

        let fencedCodeBeforeHeading = "```bash\n# shell comment inside fence\necho ok\n```\n## Post-fence heading" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: fencedCodeBeforeHeading, role: .engine).title,
            "Post-fence heading"
        )

        let onlyFencedComment = "```python\n# not a markdown heading\n```" + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: onlyFencedComment, role: .engine).title,
            CoordinatorChatLargeMessagePresentation.fallbackTitle
        )

        let noHeading = "Plain automatic payload with no recognized header and no ATX heading." + body
        XCTAssertEqual(
            CoordinatorChatLargeMessagePresentation(text: noHeading, role: .engine).title,
            "Full message"
        )
    }

    func testExpandAndCollapseToggleInHostedView() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let firstLineMarker = "FIRST_LINE_MARKER_1"
            let tailMarker = "TAIL_MARKER_LINE_320"
            let lines = [firstLineMarker]
                + (2...319).map { "Line \($0): message content for coordinator pane" }
                + [tailMarker]
            let largeText = lines.joined(separator: "\n")

            for role in [CoordinatorChatMessageRole.engine, .peer, .coordinator, .operator] {
                let item = CoordinatorChatItem(
                    id: "large-\(role)",
                    seq: 1,
                    updatedSeq: 1,
                    tsMs: 1_000,
                    kind: .message(CoordinatorChatMessageItem(
                        role: role,
                        text: largeText,
                        clientMessageId: nil,
                        messageId: nil,
                        sender: role == .peer ? "Audit helper" : nil
                    ))
                )
                let hosted = hostedRow(CoordinatorChatItemRow(item: item))
                defer { hosted.window.orderOut(nil) }

                let toggleElement = try XCTUnwrap(
                    findToggleElement(in: hosted.hosting),
                    "Expected toggle button for collapsed \(role) message"
                )
                let collapsedLabel = toggleElement.label
                XCTAssertTrue(collapsedLabel.hasPrefix("Show full message ("), "Unexpected label: \(collapsedLabel)")
                let collapsedVisible = visibleText(in: hosted.hosting)
                XCTAssertFalse(
                    collapsedVisible.contains(tailMarker),
                    "Tail marker must not appear while collapsed for \(role)"
                )
                if CoordinatorChatLargeMessagePresentation.isAutomaticRole(role) {
                    XCTAssertFalse(
                        collapsedVisible.contains(firstLineMarker),
                        "Collapsed automatic \(role) row must not render a body preview"
                    )
                    XCTAssertTrue(
                        selectablePlainTexts(in: hosted.hosting).isEmpty,
                        "Collapsed automatic \(role) row must not build StructuredText markdown"
                    )
                } else {
                    XCTAssertTrue(
                        collapsedVisible.contains(firstLineMarker),
                        "Collapsed \(role) preview should keep its leading preview lines"
                    )
                }

                let collapsedHeight = hosted.hosting.fittingSize.height

                // Click to expand.
                toggleElement.press()
                settle(hosted.hosting)

                let expandedElement = try XCTUnwrap(findToggleElement(in: hosted.hosting))
                XCTAssertEqual(expandedElement.label, "Collapse message")
                let expandedSelectable = selectablePlainTexts(in: hosted.hosting).joined(separator: "\n")
                XCTAssertTrue(
                    expandedSelectable.contains(firstLineMarker) && expandedSelectable.contains(tailMarker),
                    "Opened \(role) message must expose complete selectable text"
                )
                let expandedHeight = hosted.hosting.fittingSize.height
                XCTAssertGreaterThan(expandedHeight, collapsedHeight)

                // Click again to collapse.
                expandedElement.press()
                settle(hosted.hosting)

                let recollapsedElement = try XCTUnwrap(findToggleElement(in: hosted.hosting))
                XCTAssertEqual(recollapsedElement.label, collapsedLabel)
                XCTAssertFalse(
                    visibleText(in: hosted.hosting).contains(tailMarker),
                    "Tail marker must disappear after collapsing again"
                )
            }
        }
    }

    func testSameCollapseRuleAppliesAcrossLiveReloadedFetchAndEarlierHistoricalSessions() {
        AccessibilityTestHelpers.withAccessibilityTree {
            let histHandoffBody = "[Boss handoff update write_id=hw_hist from=main]\n"
                + (1...55).map { "HIST_HANDOFF_BODY_\($0): archived session context line" }.joined(separator: "\n")
            let histShortText = "HIST_SHORT_ENGINE_NOTICE: workspace check complete."
            let fetchBriefBody = "[Boss coordinator session start: automatic handoff brief from the engine]\n"
                + (1...80).map { "FETCH_BRIEF_BODY_\($0): reloaded generation brief line" }.joined(separator: "\n")
            let liveShortText = "LIVE_SHORT_ENGINE_NOTICE: instructions refreshed."
            let liveArrivedHandoff = "[Boss handoff update write_id=hw_live from=bg]\n"
                + (1...50).map { "LIVE_HANDOFF_BODY_\($0): live delta line" }.joined(separator: "\n")

            let histItems: [CoordinatorChatHistoricalItem] = [
                CoordinatorChatHistoricalItem(
                    itemUid: "sess-old:h1",
                    sessionId: "sess-old",
                    turnUid: "sess-old:t1",
                    compactionBefore: false,
                    createdAtMs: 1_000,
                    item: makeMessageItem(id: "h1", seq: 1, role: .engine, text: histHandoffBody),
                    itemSeq: 1
                ),
                CoordinatorChatHistoricalItem(
                    itemUid: "sess-old:h2",
                    sessionId: "sess-old",
                    turnUid: "sess-old:t2",
                    compactionBefore: false,
                    createdAtMs: 2_000,
                    item: makeMessageItem(id: "h2", seq: 2, role: .engine, text: histShortText),
                    itemSeq: 2
                ),
            ]
            let divider = CoordinatorChatSessionDivider(
                sessionId: "sess-old",
                driver: "claude",
                sourceKind: "interactive",
                startedAtMs: 1_000,
                endedAtMs: 3_000,
                generationId: "gen-old",
                startReason: "context_rotation"
            )
            let reloadedItems: [CoordinatorChatItem] = [
                makeMessageItem(id: "f1", seq: 1, role: .engine, text: fetchBriefBody),
                makeMessageItem(id: "f2", seq: 2, role: .engine, text: liveShortText),
            ]

            let model = CoordinatorChatModel(publishInterval: .zero)
            model.fetch = { _ in "fetch-req-1" }
            model.appSessionRegistered()
            model.loadCrossSessionFixture(
                historyItems: histItems,
                sessionDividers: [divider],
                nextCursor: nil,
                liveGeneration: "gen-live",
                liveItems: []
            )
            model.apply(
                .fetch(CoordinatorChatFetchOutcome(
                    generation: "gen-live",
                    items: reloadedItems,
                    lastSeq: 2,
                    state: makeConnectionState(sessionId: "sess-live", lastSeq: 2),
                    inProgress: nil
                )),
                requestId: nil
            )
            model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .item(makeMessageItem(id: "f3", seq: 3, role: .engine, text: liveArrivedHandoff))
            ))

            let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: model).frame(width: 480, height: 760))
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 480, height: 760),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = host
            defer {
                window.contentView = nil
                window.orderOut(nil)
            }
            settle(host)

            let selectable = selectablePlainTexts(in: host).joined(separator: "\n")
            XCTAssertTrue(selectable.contains("HIST_SHORT_ENGINE_NOTICE"), "Historical short engine message stays inline")
            XCTAssertTrue(selectable.contains("LIVE_SHORT_ENGINE_NOTICE"), "Reloaded short engine message stays inline")
            XCTAssertFalse(selectable.contains("HIST_HANDOFF_BODY_1"), "Historical long handoff collapses without markdown body")
            XCTAssertFalse(selectable.contains("FETCH_BRIEF_BODY_1"), "Reloaded session brief collapses without markdown body")
            XCTAssertFalse(selectable.contains("LIVE_HANDOFF_BODY_1"), "Live long handoff collapses without markdown body")

            let allVisible = visibleText(in: host)
            XCTAssertTrue(allVisible.contains("Session brief"))
            XCTAssertTrue(allVisible.contains("Handoff updated"))
        }
    }

    func testOpenAndClosedStateSurvivesLazyRowRecyclingTranscriptRefreshAndPanelRemount() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let autoMidBody = "# Mid engine checklist\n\n"
                + (1...28).map { "AUTO_MID_LINE_\($0): engine verification item with detailed context notes." }
                    .joined(separator: "\n")
            XCTAssertGreaterThan(autoMidBody.utf8.count, CoordinatorChatLargeMessagePresentation.automaticByteThreshold)
            XCTAssertLessThan(autoMidBody.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

            let peerMidBody = "# Peer audit summary\n\n"
                + (1...28).map { "PEER_MID_LINE_\($0): background peer report finding with detailed context notes." }
                    .joined(separator: "\n")
            XCTAssertGreaterThan(peerMidBody.utf8.count, CoordinatorChatLargeMessagePresentation.automaticByteThreshold)
            XCTAssertLessThan(peerMidBody.utf8.count, CoordinatorChatTimelineSegment.mountedMessageBytes)

            let items: [CoordinatorChatItem] = [
                makeMessageItem(id: "lead-1", seq: 1, role: .operator, text: "Check automatic message durability."),
                makeMessageItem(id: "auto-mid", seq: 2, role: .engine, text: autoMidBody),
                CoordinatorChatItem(
                    id: "peer-mid",
                    seq: 3,
                    updatedSeq: 3,
                    tsMs: 3_000,
                    kind: .message(CoordinatorChatMessageItem(
                        role: .peer,
                        text: peerMidBody,
                        clientMessageId: nil,
                        messageId: nil,
                        sender: "Audit worker"
                    ))
                ),
                makeMessageItem(id: "other-thread-item", seq: 4, role: .coordinator, text: "Tagged to another thread."),
            ]

            let model = CoordinatorChatModel(publishInterval: .zero)
            model.appSessionRegistered()
            model.loadFixture(items: items)
            model.apply(CoordinatorChatTopicEvent(
                generation: "fixture-gen-1",
                update: .threads(
                    upserted: [
                        CoordinatorThreadSummary(
                            id: "thr-other",
                            primaryProductId: "prod-1",
                            title: "Other thread",
                            statusLine: "Filtered thread",
                            status: .active
                        )
                    ],
                    removedIds: [],
                    itemThreads: [
                        CoordinatorChatItemThreadTags(
                            itemUid: "gen:fixture-gen-1:other-thread-item",
                            threadIds: ["thr-other"]
                        )
                    ],
                    threadsEnabled: true
                )
            ))

            final class PanelCollapseToggle: ObservableObject {
                @Published var isCollapsed = false
            }
            struct CollapsibleHost: View {
                let model: CoordinatorChatModel
                @ObservedObject var toggle: PanelCollapseToggle
                let probe: CoordinatorChatRenderProbe
                var body: some View {
                    if !toggle.isCollapsed {
                        HostedCoordinatorChatPanel(model: model)
                            .environment(\.coordinatorChatRenderProbe, probe)
                    } else {
                        Color.clear
                    }
                }
            }

            let toggleState = PanelCollapseToggle()
            let probe = CoordinatorChatRenderProbe()
            let host = NSHostingView(
                rootView: CollapsibleHost(model: model, toggle: toggleState, probe: probe)
                    .frame(width: 460, height: 640)
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 460, height: 640),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = host
            defer {
                window.contentView = nil
                window.orderOut(nil)
            }
            settle(host)

            XCTAssertNotNil(probe.rowFrames["gen:fixture-gen-1:auto-mid"])
            XCTAssertNotNil(probe.rowFrames["gen:fixture-gen-1:peer-mid"])
            XCTAssertFalse(selectablePlainTexts(in: host).joined(separator: "\n").contains("AUTO_MID_LINE_28"))
            XCTAssertFalse(selectablePlainTexts(in: host).joined(separator: "\n").contains("PEER_MID_LINE_28"))

            // Open peer-mid first (lower row), then auto-mid (upper row).
            let openButtons = {
                var found: [NSObject] = []
                AccessibilityTestHelpers.walk(host) { el in
                    if AccessibilityTestHelpers.identifier(of: el) == "coordinator-chat-message-toggle",
                       (AccessibilityTestHelpers.label(of: el) ?? "").hasPrefix("Show full message (")
                    {
                        found.append(el)
                    }
                }
                return found
            }
            let initialOpenButtons = openButtons()
            XCTAssertEqual(initialOpenButtons.count, 2)
            XCTAssertTrue(AccessibilityTestHelpers.performPress(initialOpenButtons[1]))
            settle(host)
            let remainingOpen = try XCTUnwrap(openButtons().first)
            XCTAssertTrue(AccessibilityTestHelpers.performPress(remainingOpen))
            settle(host)

            // 1. Unmount/recycle both rows completely via thread filtering, refresh via .fetch
            // (including inserting an oversized >4 KB message that changes segment container structure
            // from .lazy to .mounted), and unmount/remount the entire panel.
            model.selectThreadFilter(
                "thr-other",
                unfilteredSnapshot: model.followState.captureScrollSnapshot()
            )
            settle(host)
            XCTAssertNil(
                probe.rowFrames["gen:fixture-gen-1:auto-mid"],
                "auto-mid must completely unmount from the view tree so view-state recycling is exercised"
            )
            XCTAssertNil(
                probe.rowFrames["gen:fixture-gen-1:peer-mid"],
                "peer-mid must completely unmount from the view tree so view-state recycling is exercised"
            )

            let oversizedTail = makeMessageItem(
                id: "oversized-tail",
                seq: 5,
                role: .coordinator,
                text: String(repeating: "Detailed coordinator reply paragraph causing segment container transition.\n", count: 75)
            )
            let refreshedItems = items.map { item in
                CoordinatorChatItem(
                    id: item.id,
                    seq: item.seq,
                    updatedSeq: item.updatedSeq + 100,
                    tsMs: item.tsMs,
                    kind: item.kind
                )
            } + [oversizedTail]

            model.clearThreadFilter()
            model.apply(
                .fetch(CoordinatorChatFetchOutcome(
                    generation: "fixture-gen-1",
                    items: refreshedItems,
                    lastSeq: 205,
                    state: makeConnectionState(sessionId: "gen:fixture-gen-1", lastSeq: 205),
                    inProgress: nil
                )),
                requestId: nil
            )
            toggleState.isCollapsed = true
            settle(host)
            toggleState.isCollapsed = false
            settle(host)

            // Scroll each recreated row into the viewport so CoordinatorChatRowTextTracking enables selection,
            // and confirm both remounted in the opened state.
            let remountedScroll = try XCTUnwrap(findTranscriptScroll(in: host))
            let autoFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:auto-mid"])
            remountedScroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, autoFrame.minY - 12)))
            remountedScroll.reflectScrolledClipView(remountedScroll.contentView)
            settle(host)
            XCTAssertTrue(
                selectablePlainTexts(in: host).joined(separator: "\n").contains("AUTO_MID_LINE_28"),
                "Opened engine row must survive view teardown, segment transition, and .fetch refresh"
            )

            let peerFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:peer-mid"])
            remountedScroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, peerFrame.minY - 12)))
            remountedScroll.reflectScrolledClipView(remountedScroll.contentView)
            settle(host)
            XCTAssertTrue(
                selectablePlainTexts(in: host).joined(separator: "\n").contains("PEER_MID_LINE_28"),
                "Opened peer row must survive view teardown, segment transition, and .fetch refresh"
            )

            // Close auto-mid, unmount/recycle via thread filter again, and verify closed state survives too.
            remountedScroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, autoFrame.minY - 12)))
            remountedScroll.reflectScrolledClipView(remountedScroll.contentView)
            settle(host)
            let closeAuto = try XCTUnwrap(AccessibilityTestHelpers.findFirst(in: host) { el in
                AccessibilityTestHelpers.identifier(of: el) == "coordinator-chat-message-toggle"
                    && AccessibilityTestHelpers.label(of: el) == "Collapse message"
            })
            XCTAssertTrue(AccessibilityTestHelpers.performPress(closeAuto))
            settle(host)

            model.selectThreadFilter("thr-other", unfilteredSnapshot: model.followState.captureScrollSnapshot())
            settle(host)
            XCTAssertNil(probe.rowFrames["gen:fixture-gen-1:auto-mid"])
            model.clearThreadFilter()
            settle(host)

            let closedAutoFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:auto-mid"])
            remountedScroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, closedAutoFrame.minY - 12)))
            remountedScroll.reflectScrolledClipView(remountedScroll.contentView)
            settle(host)
            XCTAssertFalse(
                selectablePlainTexts(in: host).joined(separator: "\n").contains("AUTO_MID_LINE_28"),
                "Closed state must survive row teardown and recreation"
            )

            let stillOpenPeerFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:peer-mid"])
            remountedScroll.contentView.scroll(to: NSPoint(x: 0, y: max(0, stillOpenPeerFrame.minY - 12)))
            remountedScroll.reflectScrolledClipView(remountedScroll.contentView)
            settle(host)
            XCTAssertTrue(
                selectablePlainTexts(in: host).joined(separator: "\n").contains("PEER_MID_LINE_28"),
                "Sibling opened peer row must remain open"
            )
        }
    }

    func testClosingOpenedAutomaticMessageReturnsReaderToPreOpenPosition() throws {
        try exerciseClosingAutomaticMessage(openWhileFollowing: false)
    }

    func testClosingAutomaticMessageOpenedAtBottomResumesFollowing() throws {
        try exerciseClosingAutomaticMessage(openWhileFollowing: true)
    }

    func testClosingAutomaticMessageWithLongSurroundingRunsRestoresPositionAndFollow() throws {
        try exerciseClosingAutomaticMessage(openWhileFollowing: false, precedingCount: 24, followingCount: 24)
    }

    func testOpenedMultiScreenAutomaticMessageKeepsReadingRowStableAcrossScroll() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let handoffText = "[Boss handoff update write_id=hw_scroll from=main]\n"
                + (1...180).map { "HANDOFF_SCROLL_LINE_\($0): detailed session handoff entry for measured height." }
                    .joined(separator: "\n")
            let preceding = CoordinatorChatTimelineSegment.mountedRunLimit + 8
            let following = preceding + 32
            var items: [CoordinatorChatItem] = []
            for idx in 1...preceding {
                items.append(makeMessageItem(
                    id: "before-\(idx)",
                    seq: UInt64(idx),
                    role: .coordinator,
                    text: "Earlier message \(idx) above the handoff.\n\nSecond paragraph for realistic row height."
                ))
            }
            items.append(makeMessageItem(id: "handoff-mid", seq: UInt64(preceding + 1), role: .engine, text: handoffText))
            for idx in 1...following {
                items.append(makeMessageItem(
                    id: "after-\(idx)",
                    seq: UInt64(preceding + 1 + idx),
                    role: .operator,
                    text: "Later message \(idx) below the handoff.\n\nSecond paragraph for realistic row height."
                ))
            }

            let model = CoordinatorChatModel(publishInterval: .zero)
            model.appSessionRegistered()
            model.loadFixture(items: items)
            XCTAssertEqual(
                model.timelineSegments.map(\.id),
                [
                    "lazy-start-gen:fixture-gen-1:before-1",
                    "mounted-gen:fixture-gen-1:handoff-mid",
                    "lazy-start-gen:fixture-gen-1:after-1",
                ]
            )

            let probe = CoordinatorChatRenderProbe()
            let host = NSHostingView(
                rootView: HostedCoordinatorChatPanel(model: model)
                    .environment(\.coordinatorChatRenderProbe, probe)
                    .frame(width: 460, height: 560)
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 460, height: 560),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = host
            defer {
                window.contentView = nil
                window.orderOut(nil)
            }
            settle(host)

            let scroll = try XCTUnwrap(findTranscriptScroll(in: host))
            model.followState.pauseFollowing()
            if probe.rowFrames["gen:fixture-gen-1:handoff-mid"] == nil {
                let doc = try XCTUnwrap(scroll.documentView)
                let step = max(120, scroll.contentView.bounds.height * 0.7)
                var y = max(0, doc.frame.height - scroll.contentView.bounds.height)
                for _ in 0..<20 where probe.rowFrames["gen:fixture-gen-1:handoff-mid"] == nil {
                    y = max(0, y - step)
                    scroll.contentView.scroll(to: NSPoint(x: 0, y: y))
                    scroll.reflectScrolledClipView(scroll.contentView)
                    settle(host)
                    if y == 0 { break }
                }
            }

            let openToggle = try XCTUnwrap(findToggleElement(in: host))
            openToggle.press()
            settle(host)
            XCTAssertEqual(
                model.timelineSegments.map(\.id),
                [
                    "lazy-start-gen:fixture-gen-1:before-1",
                    "mounted-gen:fixture-gen-1:handoff-mid",
                    "lazy-start-gen:fixture-gen-1:after-1",
                ],
                "Opening must not re-segment neighbouring containers"
            )

            let readingID = "gen:fixture-gen-1:handoff-mid"
            let readingFrame = try XCTUnwrap(probe.rowFrames[readingID])
            let readingMinY = max(0, readingFrame.minY - 40)
            scroll.contentView.scroll(to: NSPoint(x: 0, y: readingMinY))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            let settledReading = try XCTUnwrap(probe.rowFrames[readingID])
            let preOffset = scroll.documentVisibleRect.minY
            let preRowViewportOffset = settledReading.minY - preOffset
            let preRowMinY = settledReading.minY
            let preHeight = try XCTUnwrap(scroll.documentView?.frame.height)

            let doc = try XCTUnwrap(scroll.documentView)
            let viewportHeight = scroll.contentView.bounds.height
            let maxOffset = max(0, doc.frame.height - viewportHeight)
            let farY = min(maxOffset, settledReading.maxY + viewportHeight)
            XCTAssertGreaterThanOrEqual(
                farY,
                settledReading.maxY,
                "Must scroll past the opened report's maxY"
            )
            scroll.contentView.scroll(to: NSPoint(x: 0, y: farY))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            let farReading = try XCTUnwrap(probe.rowFrames[readingID])
            XCTAssertFalse(
                farReading.intersects(scroll.documentVisibleRect),
                "The opened report must leave the viewport after scrolling past it"
            )
            XCTAssertEqual(
                scroll.documentView?.frame.height ?? 0,
                preHeight,
                accuracy: 2,
                "Scrolling past an opened multi-screen automatic message must not change measured height"
            )

            scroll.contentView.scroll(to: NSPoint(x: 0, y: preOffset))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            let backReading = try XCTUnwrap(probe.rowFrames[readingID])
            XCTAssertEqual(backReading.minY, preRowMinY, accuracy: 2)
            XCTAssertEqual(
                backReading.minY - scroll.documentVisibleRect.minY,
                preRowViewportOffset,
                accuracy: 4,
                "The reading row must stay at its pre-scroll viewport offset after scrolling past and back"
            )
        }
    }

    private func exerciseClosingAutomaticMessage(
        openWhileFollowing: Bool,
        precedingCount: Int = 12,
        followingCount: Int = 16
    ) throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let handoffText = "[Boss handoff update write_id=hw_mid from=main]\n"
                + (1...180).map { "HANDOFF_MID_LINE_\($0): detailed session handoff entry for scroll restoration." }
                    .joined(separator: "\n")

            var items: [CoordinatorChatItem] = []
            for idx in 1...precedingCount {
                items.append(makeMessageItem(
                    id: "before-\(idx)",
                    seq: UInt64(idx),
                    role: idx.isMultiple(of: 2) ? .coordinator : .operator,
                    text: "Earlier message \(idx) above the handoff update.\n\nSecond paragraph for realistic row height."
                ))
            }
            let midSeq = precedingCount + 10
            items.append(makeMessageItem(id: "handoff-mid", seq: UInt64(midSeq), role: .engine, text: handoffText))
            let tailCount = openWhileFollowing ? 0 : followingCount
            for idx in 0..<tailCount {
                let seq = midSeq + 1 + idx
                items.append(makeMessageItem(
                    id: "after-\(seq)",
                    seq: UInt64(seq),
                    role: seq.isMultiple(of: 2) ? .coordinator : .operator,
                    text: "Later message \(seq) below the handoff update.\n\nSecond paragraph for realistic row height."
                ))
            }

            let model = CoordinatorChatModel(publishInterval: .zero)
            model.appSessionRegistered()
            model.loadFixture(items: items)

            let probe = CoordinatorChatRenderProbe()
            let host = NSHostingView(
                rootView: HostedCoordinatorChatPanel(model: model)
                    .environment(\.coordinatorChatRenderProbe, probe)
                    .frame(width: 460, height: 560)
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 460, height: 560),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = host
            defer {
                window.contentView = nil
                window.orderOut(nil)
            }
            settle(host)

            let scroll = try XCTUnwrap(findTranscriptScroll(in: host))
            if !openWhileFollowing { model.followState.pauseFollowing() }
            if precedingCount > CoordinatorChatTimelineSegment.mountedRunLimit,
               probe.rowFrames["gen:fixture-gen-1:handoff-mid"] == nil {
                // Step upward through the lazy transcript until the collapsed target row is realized.
                let doc = try XCTUnwrap(scroll.documentView)
                let step = max(120, scroll.contentView.bounds.height * 0.7)
                var y = max(0, doc.frame.height - scroll.contentView.bounds.height)
                for _ in 0..<20 where probe.rowFrames["gen:fixture-gen-1:handoff-mid"] == nil {
                    y = max(0, y - step)
                    scroll.contentView.scroll(to: NSPoint(x: 0, y: y))
                    scroll.reflectScrolledClipView(scroll.contentView)
                    settle(host)
                    if y == 0 { break }
                }
            }
            var midRowFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:handoff-mid"])
            var preOpenMinY = openWhileFollowing ? scroll.documentVisibleRect.minY : max(0, midRowFrame.minY - 90)
            XCTAssertEqual(model.followState.isFollowing, openWhileFollowing)
            scroll.contentView.scroll(to: NSPoint(x: 0, y: preOpenMinY))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            // Isolated oversized reports leave neighbouring lazy rows still
            // measuring after the first jump; re-pin 90 pt above the settled row.
            if !openWhileFollowing {
                midRowFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:handoff-mid"])
                preOpenMinY = max(0, midRowFrame.minY - 90)
                scroll.contentView.scroll(to: NSPoint(x: 0, y: preOpenMinY))
                scroll.reflectScrolledClipView(scroll.contentView)
                settle(host)
            }
            XCTAssertEqual(scroll.documentVisibleRect.minY, preOpenMinY, accuracy: 2)

            // Open handoff-mid, then scroll 1,800 pt deep inside its expanded body.
            let openToggle = try XCTUnwrap(findToggleElement(in: host))
            openToggle.press()
            settle(host)

            let deepMinY = preOpenMinY + 1_800
            scroll.contentView.scroll(to: NSPoint(x: 0, y: deepMinY))
            scroll.reflectScrolledClipView(scroll.contentView)
            settle(host)
            XCTAssertEqual(scroll.documentVisibleRect.minY, deepMinY, accuracy: 2)

            // Close via the bottom collapse button while scrolled deep inside the message.
            // A recycled SwiftUI geometry action can clear this cache while
            // the actual native row remains mounted and measurable.
            model.followState.noteRowFrame("gen:fixture-gen-1:handoff-mid", frame: nil)
            let closeBottom = try XCTUnwrap(
                AccessibilityTestHelpers.findIdentifier("coordinator-chat-message-collapse-bottom", in: host)
                    ?? AccessibilityTestHelpers.findButton(labeled: "Collapse message", in: host)
            )
            XCTAssertTrue(AccessibilityTestHelpers.performPress(closeBottom))
            settle(host)

            if !openWhileFollowing && precedingCount > CoordinatorChatTimelineSegment.mountedRunLimit {
                // Preceding lazy rows may finish measuring while the message is open,
                // shifting document Y; assert the row returns to the same viewport offset.
                let restoredMidFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:handoff-mid"])
                let preOpenRowViewportOffset = midRowFrame.minY - preOpenMinY
                XCTAssertEqual(
                    restoredMidFrame.minY - scroll.documentVisibleRect.minY,
                    preOpenRowViewportOffset,
                    accuracy: 4,
                    "Closing an opened automatic message must return the row to its pre-open viewport offset"
                )

                // Move the clip view before growing the row above. A 60 pt
                // programmatic shift does not clear a pending restore; a stuck
                // restore would snap back to the pre-open offset on growth.
                let shiftedOffset = scroll.documentVisibleRect.minY + 60
                scroll.contentView.scroll(to: NSPoint(x: 0, y: shiftedOffset))
                scroll.reflectScrolledClipView(scroll.contentView)
                settle(host)
                XCTAssertEqual(scroll.documentVisibleRect.minY, shiftedOffset, accuracy: 2)
                let shiftedMidFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:handoff-mid"])
                let shiftedViewportOffset = shiftedMidFrame.minY - scroll.documentVisibleRect.minY

                // Grow a measured row above the restored message. This only
                // keeps the viewport offset if collapse restore finished and
                // reading-anchor correction is active again; pinToBottom would
                // clear a stuck restore and hide that failure.
                let grown = CoordinatorChatItem(
                    id: "before-1",
                    seq: 1,
                    updatedSeq: 10_000,
                    tsMs: 1_000,
                    kind: .message(CoordinatorChatMessageItem(
                        role: .operator,
                        text: "Earlier message 1 above the handoff update.\n\n"
                            + String(
                                repeating: "Extra paragraph to grow the row above the restored message.\n\n",
                                count: 12
                            ),
                        clientMessageId: nil,
                        messageId: nil,
                        sender: nil
                    ))
                )
                model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(grown)))
                settle(host)
                let afterGrowthFrame = try XCTUnwrap(probe.rowFrames["gen:fixture-gen-1:handoff-mid"])
                XCTAssertGreaterThan(
                    afterGrowthFrame.minY,
                    shiftedMidFrame.minY + 40,
                    "Growing a preceding row must move the restored message down in the document"
                )
                XCTAssertEqual(
                    afterGrowthFrame.minY - scroll.documentVisibleRect.minY,
                    shiftedViewportOffset,
                    accuracy: 4,
                    "After collapse restore, growing a row above must keep the restored row's viewport offset"
                )
            } else {
                XCTAssertEqual(
                    scroll.documentVisibleRect.minY,
                    preOpenMinY,
                    accuracy: 4,
                    "Closing an opened automatic message must return the reader to their pre-open position"
                )
            }
            XCTAssertEqual(model.followState.isFollowing, openWhileFollowing)
        }
    }

    func testCollapsedPreviewDisablesCodeBlockCopyUntilExpanded() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let codeLines = (1...320).map { "echo \"step \($0)\"" }.joined(separator: "\n")
            let fencedMessage = "Run this script:\n\n```bash\n\(codeLines)\n```"
            let item = CoordinatorChatItem(
                id: "large-code-fence",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: fencedMessage,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            let hosted = hostedRow(CoordinatorChatItemRow(item: item))
            defer { hosted.window.orderOut(nil) }

            XCTAssertTrue(
                findCopyButtons(in: hosted.hosting).isEmpty,
                "Collapsed preview must not offer Copy on a truncated code fence"
            )
            XCTAssertNil(
                AccessibilityTestHelpers.findIdentifier("coordinator-chat-copy-code", in: hosted.hosting),
                "Collapsed preview must not expose a Copy accessibility element"
            )

            let toggleElement = try XCTUnwrap(findToggleElement(in: hosted.hosting))
            toggleElement.press()
            settle(hosted.hosting)

            XCTAssertFalse(
                findCopyButtons(in: hosted.hosting).isEmpty,
                "Expanded full message must offer Copy on the complete code block"
            )
        }
    }

    func testExpandingLargeMessageWhileFollowingDoesNotJumpToBottom() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let model = CoordinatorChatModel()
            model.appSessionRegistered()
            let largeLines = (1...320).map { "Brief line \($0): coordinator context detail" }.joined(separator: "\n")
            let briefItem = CoordinatorChatItem(
                id: "brief-1",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .engine,
                    text: largeLines,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            let ackItem = CoordinatorChatItem(
                id: "ack-2",
                seq: 2,
                updatedSeq: 2,
                tsMs: 2_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: "Ready to help.",
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
            model.loadFixture(items: [briefItem, ackItem])

            let host = NSHostingView(
                rootView: CoordinatorChatPanel(model: model).frame(width: 460, height: 620)
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 460, height: 620),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.contentView = host
            defer {
                window.contentView = nil
                window.orderOut(nil)
            }
            settle(host)

            let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
            let beforeHeight = scroll.documentView?.frame.height ?? 0
            let beforeMinY = scroll.documentVisibleRect.minY

            let toggle = try XCTUnwrap(
                findToggleElement(in: host),
                "Expected collapsed toggle for large brief inside CoordinatorChatPanel"
            )
            toggle.press()
            settle(host)

            let afterHeight = scroll.documentView?.frame.height ?? 0
            XCTAssertGreaterThan(afterHeight, beforeHeight + 500, "Expanding should grow the transcript substantially")

            let visibleRect = scroll.documentVisibleRect
            XCTAssertLessThan(
                visibleRect.maxY,
                afterHeight - 100,
                "Expanding while following must not jump the viewport to the bottom of the expanded message"
            )
            XCTAssertEqual(
                visibleRect.minY,
                beforeMinY,
                accuracy: 40,
                "Viewport top should remain near the expanded message rather than jumping past the revealed text"
            )
            XCTAssertNotNil(
                AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host),
                "Pausing tail-follow on expand should expose the Jump to latest control"
            )
        }
    }

    func testSmallMessageHasNoToggleButton() {
        let item = CoordinatorChatItem(
            id: "small-1",
            seq: 1,
            updatedSeq: 1,
            tsMs: 1_000,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator,
                text: "Ordinary short reply.",
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
        let hosted = hostedRow(CoordinatorChatItemRow(item: item))
        defer { hosted.window.orderOut(nil) }

        XCTAssertNil(findToggleElement(in: hosted.hosting))
    }

    // MARK: - Helpers

    private struct AccessibilityTarget {
        let label: String
        let press: () -> Void
    }

    private func hostedRow(_ row: CoordinatorChatItemRow) -> (hosting: NSHostingView<some View>, window: NSWindow) {
        let hosting = NSHostingView(
            rootView: row
                .frame(width: 460, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
        )
        hosting.appearance = NSAppearance(named: .aqua)
        hosting.frame = NSRect(x: 0, y: 0, width: 460, height: 1200)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 460, height: 1200),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = hosting
        settle(hosting)
        return (hosting, window)
    }

    private func settle(_ view: NSView) {
        for _ in 0..<8 {
            view.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        }
        if let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds) {
            view.cacheDisplay(in: view.bounds, to: bitmap)
        }
    }

    private func findCopyButtons(in root: NSView) -> [NSView] {
        var matches: [NSView] = []
        func walk(_ view: NSView) {
            let label = (view as? NSButton)?.accessibilityLabel() ?? view.accessibilityLabel() ?? ""
            if label == "Copy code block" || view.accessibilityIdentifier() == "coordinator-chat-copy-code" {
                matches.append(view)
            }
            for child in view.subviews {
                walk(child)
            }
        }
        walk(root)
        return matches
    }

    private func findToggleElement(in root: NSView) -> AccessibilityTarget? {
        guard let node = AccessibilityTestHelpers.findFirst(in: root, matching: { element in
            let id = AccessibilityTestHelpers.identifier(of: element) ?? ""
            let label = AccessibilityTestHelpers.label(of: element) ?? ""
            return id == "coordinator-chat-message-toggle"
                || label.hasPrefix("Show full message (")
                || label == "Collapse message"
        }) else {
            return nil
        }
        let label = AccessibilityTestHelpers.label(of: node) ?? ""
        return AccessibilityTarget(label: label) {
            AccessibilityTestHelpers.performPress(node)
        }
    }

    private func visibleText(in root: NSView) -> String {
        var chunks: [String] = []
        func walkView(_ view: NSView) {
            if let textView = view as? NSTextView {
                chunks.append(textView.string)
            } else if let textField = view as? NSTextField {
                chunks.append(textField.stringValue)
            }
            if let value = view.accessibilityValue() as? String, !value.isEmpty {
                chunks.append(value)
            }
            for child in view.subviews {
                walkView(child)
            }
        }
        walkView(root)

        AccessibilityTestHelpers.walk(root) { node in
            if let value = AccessibilityTestHelpers.value(of: node) as? String, !value.isEmpty {
                chunks.append(value)
            }
            if let label = AccessibilityTestHelpers.label(of: node), !label.isEmpty {
                chunks.append(label)
            }
        }
        return chunks.joined(separator: "\n")
    }

    private func selectablePlainTexts(in root: NSView) -> [String] {
        var plain: [String] = []
        AccessibilityTestHelpers.walk(root) { node in
            let setter = NSSelectorFromString("setAccessibilitySelectedTextRange:")
            guard node.responds(to: setter),
                  let text = AccessibilityTestHelpers.value(of: node) as? String else { return }
            typealias SetRange = @convention(c) (AnyObject, Selector, NSRange) -> Void
            let setRange = unsafeBitCast(node.method(for: setter), to: SetRange.self)
            setRange(node, setter, NSRange(location: 0, length: text.utf16.count))
            if let selected = AccessibilityTestHelpers.property("accessibilitySelectedText", of: node) as? String {
                plain.append(selected)
            }
            setRange(node, setter, NSRange(location: 0, length: 0))
        }
        return plain + CoordinatorChatSelectionQuoteView.descendants(of: root, as: (any TextualSelectionHost).self)
            .compactMap { textHost in
                textHost.selectAll(nil)
                defer { textHost.clearSelection() }
                return textHost.selectedPlainText
            }
    }

    private func findTranscriptScroll(in root: NSView) -> NSScrollView? {
        func collect(_ view: NSView) -> [NSScrollView] {
            var result: [NSScrollView] = []
            if let sv = view as? NSScrollView { result.append(sv) }
            for sub in view.subviews { result += collect(sub) }
            return result
        }
        return collect(root).max {
            ($0.documentView?.frame.height ?? 0) < ($1.documentView?.frame.height ?? 0)
        }
    }

    private func makeMessageItem(
        id: String,
        seq: UInt64,
        role: CoordinatorChatMessageRole,
        text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: seq,
            tsMs: seq * 1_000,
            kind: .message(CoordinatorChatMessageItem(
                role: role,
                text: text,
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
    }

    private func makeConnectionState(sessionId: String, lastSeq: UInt64) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: false,
            lastSeq: lastSeq,
            phase: .idle,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: "Claude",
            agentVersion: nil,
            mode: nil,
            model: nil,
            sessionId: sessionId,
            usage: nil
        )
    }
}
