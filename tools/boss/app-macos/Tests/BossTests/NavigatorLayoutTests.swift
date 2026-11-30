import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorLayoutTests: XCTestCase {
    private func context(_ model: ChatViewModel) -> NavigatorDetailContext {
        NavigatorDetailContext(model: model, root: model.navigatorSelectedTask!, ask: nil, isReadOnly: false)
    }

    private func model(_ tasks: [WorkTask]) -> ChatViewModel {
        let model = NavigatorTestFixture.model(tasks)
        model.selectWorkCard("root")
        model.setWorkViewMode(.navigator)
        return model
    }

    func testDocumentPickerChoices() {
        XCTAssertFalse(WorkNavigatorBrief.hasMultipleDocuments(rootID: "root", askID: nil, document: .original))
        XCTAssertFalse(WorkNavigatorBrief.hasMultipleDocuments(rootID: "root", askID: "root", document: .original))
        XCTAssertTrue(WorkNavigatorBrief.hasMultipleDocuments(rootID: "root", askID: nil, document: .historical))
        let root = NavigatorTestFixture.task()
        let single = model([root])
        XCTAssertFalse(WorkNavigatorBrief(context: context(single)).hasMultipleDocuments)
        let ask = NavigatorTestFixture.task("revision", rootID: "root")
        let multiple = model([root, ask])
        XCTAssertTrue(WorkNavigatorBrief(context: context(multiple)).hasMultipleDocuments)
        single.navigator.historicalDocumentByRoot[root.id] = ask.id
        NavigatorTestFixture.snapshot(single, [root, ask])
        single.setNavigatorDocument(.historical, rootID: root.id)
        XCTAssertTrue(WorkNavigatorBrief(context: context(single)).hasMultipleDocuments)
    }

    func testActivityRowOnlyExistsForChoicesOrEndedNotice() {
        let root = NavigatorTestFixture.task()
        let model = model([root])
        XCTAssertFalse(WorkNavigatorActivity(context: context(model), workspace: nil).showsActivityPickerRow)
        model.setNavigatorActivity(executionID: "execution", rootID: root.id)
        var resting = root
        resting.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": "root", "root": [
                "section": "backlog", "sort_key": "0", "default_detail": "activity",
                "reason": ["type": "active"], "reason_label": "Waiting",
                "revisions": ["open": 0, "total": 0], "activities": [],
            ],
        ])
        NavigatorTestFixture.snapshot(model, [resting])
        let ended = WorkNavigatorActivity(context: context(model), workspace: nil)
        XCTAssertNotNil(ended.endedNotice)
        XCTAssertTrue(ended.showsActivityPickerRow)
    }

    func testLocalPaneRequiresHostedViewerAndExpandsAfterAttach() throws {
        let model = model([NavigatorTestFixture.task()])
        let context = context(model)
        let workspace = WorkersWorkspaceModel()
        let view = WorkNavigatorActivity(context: context, workspace: workspace)
        XCTAssertFalse(view.hasAgentPane)
        XCTAssertFalse(WorkNavigatorActivity(context: context, workspace: nil).hasAgentPane)
        let selected = try XCTUnwrap(model.navigatorSelectedActivity(for: context.root))
        let layout = NavigatorLocalAgentLayout(context: context, selected: selected, ended: false,
                                              isLive: true, isActive: true, workspace: workspace)
        XCTAssertFalse(layout.hasAgentPane)
        var requested: [String] = []
        workspace.onViewerAttachRequested = { requested.append($0) }
        let slot = WorkNavigatorTerminalSlot(selected: selected, ended: false, isLive: true,
                                            isActive: true, workspace: workspace)
        slot.updateAttachRequest(owner: "layout-test")
        XCTAssertEqual(requested, ["run"])
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run", slotId: 1, sessionName: "boss-1-run",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let session = try XCTUnwrap(workspace.viewer(forRunId: "run")?.session)
        XCTAssertFalse(layout.hasAgentPane, "A viewer without a host still uses a slim row")
        let host = GhosttyTerminalHostView(
            runtime: GhosttyRuntime.shared, session: session, launchSpec: session.launchSpec,
            paneMonitorEnabled: false, surfaceCreationEnabled: false
        )
        session.hostView = host
        session.terminalReady = true
        XCTAssertTrue(layout.hasAgentPane)
        XCTAssertTrue(view.hasAgentPane)
        session.hostView = nil
        XCTAssertFalse(layout.hasAgentPane)
        XCTAssertEqual(slot.presentation, .unavailable)
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "run", slotId: 1, sessionName: "boss-1-run",
            tmuxSocketPath: "invalid", summary: nil, taskTitle: nil
        ))
        XCTAssertEqual(slot.presentation, .attachFailure("the engine supplied an invalid tmux socket path"))
    }

    func testNoSelectionHasNoPane() {
        var root = NavigatorTestFixture.task()
        root.navigator = nil
        let model = model([root])
        let context = NavigatorDetailContext(model: model, root: root, ask: nil, isReadOnly: false)
        XCTAssertFalse(WorkNavigatorActivity(context: context, workspace: WorkersWorkspaceModel()).hasAgentPane)
    }

    func testCollapsedWorkspaceLayoutsRenderAtNarrowAndWideWidths() throws {
        for multiple in [false, true] {
            let root = NavigatorTestFixture.task()
            let tasks = multiple ? [root, NavigatorTestFixture.task("revision", rootID: "root")] : [root]
            let model = model(tasks)
            model.isConnected = true
            let workspace = WorkersWorkspaceModel()
            for width in [400, 900] {
                for dark in [false, true] {
                    let host = NSHostingView(rootView: WorkNavigatorActivity(context: context(model), workspace: workspace)
                        .padding(12).frame(width: CGFloat(width), height: 600)
                        .background(Color(nsColor: .windowBackgroundColor))
                        .environment(\.colorScheme, dark ? .dark : .light))
                    host.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
                    host.frame = NSRect(x: 0, y: 0, width: width, height: 600)
                    for _ in 0..<3 {
                        host.layoutSubtreeIfNeeded()
                        RunLoop.current.run(until: Date().addingTimeInterval(0.02))
                    }
                    let rep = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
                    host.cacheDisplay(in: host.bounds, to: rep)
                    let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
                    XCTAssertGreaterThan(data.count, 100)
                    if let output = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"] {
                        let name = "navigator-collapsed-\(multiple ? "multiple" : "single")-\(width)-\(dark ? "dark" : "light").png"
                        try data.write(to: URL(fileURLWithPath: output).appendingPathComponent(name))
                    }
                }
            }
        }
    }

    func testBriefPreviewControllerShowsImmediateLoadingRejectsStaleRepliesAndCaches() async throws {
        let cache = PreparedMarkdownCache(maxEntries: 8, maxTotalBytes: 1024 * 1024)
        var pending: [PreparedMarkdownKey: [CheckedContinuation<PreparedMarkdownDocument, Never>]] = [:]
        var loadCalls = 0
        let controller = NavigatorBriefPreviewController(cache: cache) { key in
            await withCheckedContinuation { continuation in
                Task { @MainActor in
                    loadCalls += 1
                    pending[key, default: []].append(continuation)
                }
            }
        }
        func waitUntil(_ label: String, predicate: () -> Bool) async throws {
            let deadline = Date().addingTimeInterval(5)
            while !predicate(), Date() < deadline {
                try await Task.sleep(for: .milliseconds(5))
            }
            XCTAssertTrue(predicate(), "Timed out waiting for \(label)")
        }

        let keyA = PreparedMarkdownKey(source: "# Historical ask\n\nFindings.", collapsedHeadings: [], baseURL: nil)
        let keyB = PreparedMarkdownKey(source: "# Original brief\n\nDetails.", collapsedHeadings: [], baseURL: nil)

        // Switching to a cold document immediately enters loading with no stale document.
        controller.select(keyA)
        XCTAssertTrue(controller.state?.isLoading == true)
        XCTAssertNil(controller.state?.preparedDocument)
        XCTAssertEqual(controller.state?.key, keyA)
        let genA = controller.generation

        try await waitUntil("load A started") { loadCalls == 1 && !(pending[keyA]?.isEmpty ?? true) }

        // Rapidly switch to B before A finishes: loading switches to B immediately.
        controller.select(keyB)
        XCTAssertTrue(controller.state?.isLoading == true)
        XCTAssertNil(controller.state?.preparedDocument)
        XCTAssertEqual(controller.state?.key, keyB)
        XCTAssertGreaterThan(controller.generation, genA)

        try await waitUntil("load B started") { loadCalls == 2 && !(pending[keyB]?.isEmpty ?? true) }

        // A late reply for A must NOT overwrite the newer B selection.
        let preparedA = PreparedMarkdownDocument.prepare(source: keyA.source, collapsedHeadings: [], baseURL: nil)
        let contA = try XCTUnwrap(pending[keyA]?.removeFirst())
        contA.resume(returning: preparedA)
        try await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(controller.state?.key, keyB)
        XCTAssertTrue(controller.state?.isLoading == true, "late reply for A must not overwrite B")

        // Completing B renders B and caches it.
        let preparedB = PreparedMarkdownDocument.prepare(source: keyB.source, collapsedHeadings: [], baseURL: nil)
        let contB = try XCTUnwrap(pending[keyB]?.removeFirst())
        contB.resume(returning: preparedB)
        try await waitUntil("B ready") { controller.state?.preparedDocument?.key == keyB }
        XCTAssertFalse(controller.state?.isLoading == true)

        // Switch to A (still uncached because stale reply was discarded), finish A,
        // then switch back to B: B must be an immediate cache hit with zero loader calls.
        controller.select(keyA)
        XCTAssertTrue(controller.state?.isLoading == true)
        try await waitUntil("reload A started") { loadCalls == 3 && !(pending[keyA]?.isEmpty ?? true) }
        let contA2 = try XCTUnwrap(pending[keyA]?.removeFirst())
        contA2.resume(returning: preparedA)
        try await waitUntil("A ready") { controller.state?.preparedDocument?.key == keyA }

        let callsBeforeWarmSwitch = loadCalls
        controller.select(keyB)
        XCTAssertEqual(loadCalls, callsBeforeWarmSwitch, "cached document must not re-invoke loader")
        XCTAssertFalse(controller.state?.isLoading == true, "cache hit must render immediately without loading state")
        XCTAssertEqual(controller.state?.preparedDocument?.key, keyB)

        // Remote or local description edit changes the key and invalidates automatically.
        let editedB = PreparedMarkdownKey(source: "# Original brief\n\nUpdated details.", collapsedHeadings: [], baseURL: nil)
        controller.select(editedB)
        XCTAssertTrue(controller.state?.isLoading == true, "changed source must invalidate cache")
        XCTAssertNil(controller.state?.preparedDocument)
        try await waitUntil("edited B started") { loadCalls == callsBeforeWarmSwitch + 1 && !(pending[editedB]?.isEmpty ?? true) }
        let preparedEditedB = PreparedMarkdownDocument.prepare(source: editedB.source, collapsedHeadings: [], baseURL: nil)
        let contEditedB = try XCTUnwrap(pending[editedB]?.removeFirst())
        contEditedB.resume(returning: preparedEditedB)
        try await waitUntil("edited B ready") { controller.state?.preparedDocument?.key == editedB }
    }

    func testPreparedMarkdownCollapsesHardRuleAndPreservesFindings() {
        let source = RevisionBriefCaptureFixture.engineShaped
        let collapsed = RevisionBriefCollapsibleHeadings.collapsedByDefault(in: source)
        XCTAssertEqual(collapsed, [RevisionBriefCollapsibleHeadings.hardRule])

        let prepared = PreparedMarkdownDocument.prepare(
            source: source,
            collapsedHeadings: collapsed,
            baseURL: nil
        )
        let legacyChunks = MarkdownHeadingSections.chunks(in: source, collapsibleHeadings: collapsed)
        XCTAssertEqual(prepared.chunks, legacyChunks)

        let foldedHeadings = prepared.chunks.compactMap { chunk -> String? in
            if case .collapsible(let heading, _) = chunk { return heading }
            return nil
        }
        XCTAssertEqual(foldedHeadings, [RevisionBriefCollapsibleHeadings.hardRule])
        XCTAssertTrue(
            prepared.chunks.contains {
                if case .plain(let text) = $0 { return text.contains("### [high]") }
                return false
            },
            "findings below HARD RULE must remain visible"
        )
        XCTAssertTrue(
            prepared.chunks.contains {
                if case .plain(let text) = $0 { return text.contains("### [medium]") }
                return false
            },
            "subsequent findings must remain visible"
        )
    }

    func testDocumentPickerKeepsHistoricalAskSelectableAfterSwitchingToOriginal() {
        let root = NavigatorTestFixture.task()
        var rev1 = NavigatorTestFixture.task("rev1", rootID: "root")
        rev1.revisionSeq = 1
        let m = model([root, rev1])
        m.navigator.historicalDocumentByRoot[root.id] = rev1.id
        m.setNavigatorDocument(.historical, rootID: root.id)
        XCTAssertTrue(WorkNavigatorBrief(context: context(m)).hasMultipleDocuments)
        m.setNavigatorDocument(.original, rootID: root.id)
        XCTAssertTrue(
            WorkNavigatorBrief(context: context(m)).hasMultipleDocuments,
            "switching from historical ask to original brief must keep historical ask reachable"
        )
        XCTAssertTrue(
            WorkNavigatorBrief.hasMultipleDocuments(
                rootID: "root",
                askID: nil,
                document: .original,
                historicalID: "rev1"
            )
        )
    }

    func testBriefSwitchTimingMeasurement() throws {
        PreparedMarkdownCache.shared.removeAll()
        var parts = ["# Large Project Task Brief\n\nOverview with **bold**, `inline_code`, and a [reference](https://example.com).\n"]
        for i in 1...30 {
            parts.append("""

            ## Section \(i): Subsystem details

            Paragraph \(i) describing architecture, invariants, and edge cases across multiple files and layers.

            - First requirement item \(i) with `code_identifier_\(i)`
            - Second requirement item \(i)
              - Nested detail \(i).1
              - Nested detail \(i).2

            ```swift
            struct Example\(i) {
                let id: String
                let count: Int
            }
            ```

            | Column A | Column B | Column C |
            | --- | --- | --- |
            | row \(i)a | row \(i)b | row \(i)c |

            """)
        }
        let largeOriginal = parts.joined()
        var root = NavigatorTestFixture.task()
        root.description = largeOriginal
        var rev1 = NavigatorTestFixture.task("rev1", rootID: "root")
        rev1.revisionSeq = 1
        rev1.description = RevisionBriefCaptureFixture.engineShaped
        var rev2 = NavigatorTestFixture.task("revision", rootID: "root")
        rev2.revisionSeq = 2
        rev2.description = RevisionBriefCaptureFixture.engineShaped

        let m = model([root, rev1, rev2])
        m.isConnected = true
        m.navigator.historicalDocumentByRoot[root.id] = rev1.id
        m.setNavigatorDocument(.historical, rootID: root.id)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1000, height: 700),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        let host = NSHostingView(rootView: WorkNavigatorDetail(model: m, registry: .navigator(workspace: nil)))
        host.frame = NSRect(x: 0, y: 0, width: 1000, height: 700)
        window.contentView = host
        func settle() {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            host.layoutSubtreeIfNeeded()
        }
        settle()

        // Single-pass prepare cost (off main thread in production)
        let p0 = CFAbsoluteTimeGetCurrent()
        let prepared = PreparedMarkdownDocument.prepare(
            source: largeOriginal,
            collapsedHeadings: RevisionBriefCollapsibleHeadings.collapsedByDefault(in: largeOriginal),
            baseURL: nil
        )
        let p1 = CFAbsoluteTimeGetCurrent()
        XCTAssertEqual(prepared.chunks.count, 31)

        // Cold switch Historical ask -> Original brief (click-frame main-thread cost)
        PreparedMarkdownCache.shared.removeAll()
        let s0 = CFAbsoluteTimeGetCurrent()
        m.setNavigatorDocument(.original, rootID: root.id)
        host.layoutSubtreeIfNeeded()
        let s1 = CFAbsoluteTimeGetCurrent()
        let deadline = Date().addingTimeInterval(2.0)
        let originalKey = PreparedMarkdownKey(source: largeOriginal, collapsedHeadings: [], baseURL: nil)
        while PreparedMarkdownCache.shared.get(originalKey) == nil, Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.005))
        }
        host.layoutSubtreeIfNeeded()
        let s2 = CFAbsoluteTimeGetCurrent()

        // Switch Original -> Current ask
        m.setNavigatorDocument(.currentAsk, rootID: root.id)
        settle()

        // Repeat switch Current ask -> Original brief (warm cache hit)
        let r0 = CFAbsoluteTimeGetCurrent()
        m.setNavigatorDocument(.original, rootID: root.id)
        host.layoutSubtreeIfNeeded()
        let r1 = CFAbsoluteTimeGetCurrent()

        print(String(format: "AFTER_TIMING bytes=%d single_pass_prepare_ms=%.1f cold_click_frame_ms=%.1f cold_ready_ms=%.1f warm_repeat_ms=%.1f",
                     largeOriginal.utf8.count,
                     (p1 - p0) * 1000,
                     (s1 - s0) * 1000,
                     (s2 - s0) * 1000,
                     (r1 - r0) * 1000))
        withExtendedLifetime(window) {}
    }
}
