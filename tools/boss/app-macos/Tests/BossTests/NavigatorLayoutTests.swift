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
        XCTAssertFalse(WorkNavigatorAgent(context: context(model), workspace: nil).showsActivityPickerRow)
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
        let ended = WorkNavigatorAgent(context: context(model), workspace: nil)
        XCTAssertNotNil(ended.endedNotice)
        XCTAssertTrue(ended.showsActivityPickerRow)
    }

    func testLocalPaneRequiresHostedViewerAndExpandsAfterAttach() throws {
        let model = model([NavigatorTestFixture.task()])
        let context = context(model)
        let workspace = WorkersWorkspaceModel()
        let selected = try XCTUnwrap(model.navigatorSelectedActivity(for: context.root))
        var requested: [String] = []
        workspace.onViewerAttachRequested = { requested.append($0) }
        let slot = WorkNavigatorTerminalSlot(selected: selected, ended: false, isLive: true,
                                            isActive: true, workspace: workspace)
        slot.updateAttachRequest(owner: "layout-test")
        XCTAssertEqual(requested, ["execution"])
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "execution", slotId: 1, sessionName: "boss-1-execution",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let session = try XCTUnwrap(workspace.viewer(forRunId: "execution")?.session)
        XCTAssertEqual(slot.presentation, .unavailable, "A viewer without a host is not a terminal")
        let host = GhosttyTerminalHostView(
            runtime: GhosttyRuntime.shared, session: session, launchSpec: session.launchSpec,
            paneMonitorEnabled: false, surfaceCreationEnabled: false
        )
        session.hostView = host
        session.terminalReady = true
        XCTAssertEqual(slot.presentation, .terminal)
        session.hostView = nil
        XCTAssertEqual(slot.presentation, .unavailable)
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "execution", slotId: 1, sessionName: "boss-1-execution",
            tmuxSocketPath: "invalid", summary: nil, taskTitle: nil
        ))
        XCTAssertEqual(slot.presentation, .attachFailure("the engine supplied an invalid tmux socket path"))
    }

    func testNoSelectionHasNoPane() {
        var root = NavigatorTestFixture.task()
        root.navigator = nil
        let model = model([root])
        let context = NavigatorDetailContext(model: model, root: root, ask: nil, isReadOnly: false)
        XCTAssertEqual(WorkNavigatorAgent(context: context, workspace: WorkersWorkspaceModel()).state, .neverStarted)
    }

    private func containsTerminalClaimView(_ view: NSView) -> Bool {
        view.subviews.contains { $0 is GhosttyTerminalClaimView || containsTerminalClaimView($0) }
    }

    func testSlotShowsTheTerminalWhenAHostAttachesAfterTheFirstRender() throws {
        let workspace = WorkersWorkspaceModel()
        _ = workspace.attachWorkerPane(EngineAttachRequest(
            runId: "execution", slotId: 1, sessionName: "boss-1-execution",
            tmuxSocketPath: "/state/boss/tmux.sock", summary: nil, taskTitle: nil
        ))
        let session = try XCTUnwrap(workspace.viewer(forRunId: "execution")?.session)
        let selected = NavigatorActivity(executionId: "execution", taskId: "root", runId: "run")
        let hostView = NSHostingView(rootView: WorkNavigatorTerminalSlot(
            selected: selected, ended: false, isLive: true, isActive: true, workspace: workspace
        ).frame(width: 400, height: 300))
        hostView.frame = NSRect(x: 0, y: 0, width: 400, height: 300)
        func settle() {
            for _ in 0..<3 {
                hostView.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }
        }
        settle()
        XCTAssertFalse(containsTerminalClaimView(hostView), "No host yet: the pending notice shows")
        // Only the session publishes when its host is created; the workspace
        // and navigator models are untouched.
        let terminal = GhosttyTerminalHostView(
            runtime: GhosttyRuntime.shared, session: session, launchSpec: session.launchSpec,
            paneMonitorEnabled: false, surfaceCreationEnabled: false
        )
        session.attach(hostView: terminal)
        settle()
        XCTAssertTrue(containsTerminalClaimView(hostView), "The late host attach re-renders the slot")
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
                    let host = NSHostingView(rootView: VStack(spacing: 0) {
                        WorkNavigatorActivity(context: context(model))
                        WorkNavigatorAgent(context: context(model), workspace: workspace)
                    }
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

    func testBriefPreviewControllerPreparesDefaultFoldsAfterTheClickFrame() async throws {
        let cache = PreparedMarkdownCache(maxEntries: 8, maxTotalBytes: 1024 * 1024)
        let controller = NavigatorBriefPreviewController(cache: cache)
        let source = "# \(RevisionBriefCollapsibleHeadings.hardRule)\n\nBoilerplate."
        controller.select(
            source: source,
            documentID: "doc"
        )
        // Synchronously after the call: loading, nothing parsed yet.
        XCTAssertTrue(controller.state?.isLoading == true)
        let deadline = Date().addingTimeInterval(5)
        while controller.state?.preparedDocument == nil, Date() < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(
            controller.state?.preparedDocument?.key.collapsedHeadings,
            [RevisionBriefCollapsibleHeadings.hardRule]
        )
    }

    func testBriefPreviewControllerSourceOverloadLeavesLoadingForDocumentsWithoutFoldHeadings() async throws {
        let cache = PreparedMarkdownCache(maxEntries: 8, maxTotalBytes: 1024 * 1024)
        var loadCalls = 0
        let controller = NavigatorBriefPreviewController(cache: cache) { key in
            await MainActor.run {
                loadCalls += 1
                return PreparedMarkdownDocument.prepare(
                    source: key.source, collapsedHeadings: key.collapsedHeadings, baseURL: key.baseURL,
                    automaticBriefFolding: key.automaticBriefFolding
                )
            }
        }
        func waitReady(_ source: String) async throws {
            let deadline = Date().addingTimeInterval(5)
            while controller.state?.preparedDocument?.key.source != source, Date() < deadline {
                try await Task.sleep(for: .milliseconds(5))
            }
            XCTAssertEqual(controller.state?.preparedDocument?.key.source, source)
        }
        let plain = "# Plain brief\n\nNo fold heading."

        // Cold document with an empty heading result must still load.
        controller.select(source: plain, documentID: "a")
        XCTAssertTrue(controller.state?.isLoading == true)
        try await waitReady(plain)
        XCTAssertEqual(loadCalls, 1)

        // A fresh controller consults the shared cache before entering loading.
        let second = NavigatorBriefPreviewController(cache: cache) { _ in
            XCTFail("loader must not run for a cached document")
            return PreparedMarkdownDocument(
                key: PreparedMarkdownKey(source: "", collapsedHeadings: [], baseURL: nil),
                chunks: [], parsed: [], editorialTopSpacings: [], documentMeasure: 0
            )
        }
        second.select(source: plain, documentID: "a")
        XCTAssertNotNil(second.state?.preparedDocument)
    }

    func testBriefPreviewControllerWarmSwitchBackSkipsLoading() async throws {
        let cache = PreparedMarkdownCache(maxEntries: 8, maxTotalBytes: 1024 * 1024)
        let controller = NavigatorBriefPreviewController(cache: cache) { key in
            await MainActor.run {
                PreparedMarkdownDocument.prepare(
                    source: key.source, collapsedHeadings: key.collapsedHeadings, baseURL: key.baseURL,
                    automaticBriefFolding: key.automaticBriefFolding
                )
            }
        }
        func settle(_ source: String) async throws {
            let deadline = Date().addingTimeInterval(5)
            while controller.state?.preparedDocument?.key.source != source, Date() < deadline {
                try await Task.sleep(for: .milliseconds(5))
            }
        }
        controller.select(source: "# A\n\nOne.", documentID: "a")
        try await settle("# A\n\nOne.")
        controller.select(source: "# B\n\nTwo.", documentID: "b")
        try await settle("# B\n\nTwo.")
        controller.select(source: "# A\n\nOne.", documentID: "a")
        XCTAssertEqual(controller.state?.preparedDocument?.key.source, "# A\n\nOne.")
    }

    func testFirstChunkAppearanceIdentityIsStableAcrossViewEvaluations() {
        let signpost = NavigatorBriefSwitchSignpost()
        let first = MarkdownFirstChunkAppearance(signpost: signpost, documentID: "a")
        XCTAssertEqual(first, MarkdownFirstChunkAppearance(signpost: signpost, documentID: "a"))
        XCTAssertNotEqual(first, MarkdownFirstChunkAppearance(signpost: signpost, documentID: "b"))
        XCTAssertNotEqual(first, MarkdownFirstChunkAppearance(signpost: NavigatorBriefSwitchSignpost(), documentID: "a"))
    }

    func testBriefSourceSelectionDefersAndDeduplicatesPreparation() async throws {
        let cache = PreparedMarkdownCache()
        var calls = 0
        let controller = NavigatorBriefPreviewController(cache: cache) { key in
            await MainActor.run {
                calls += 1
                return PreparedMarkdownDocument.prepare(
                    source: key.source, collapsedHeadings: [], baseURL: key.baseURL,
                    automaticBriefFolding: key.automaticBriefFolding
                )
            }
        }
        let source = "# \(RevisionBriefCollapsibleHeadings.hardRule)\n\nRules."
        controller.select(source: source, documentID: "doc")
        controller.select(source: source, documentID: "doc")
        XCTAssertEqual(calls, 0, "selection must yield before parsing")
        let deadline = Date().addingTimeInterval(5)
        while controller.state?.preparedDocument == nil, Date() < deadline {
            try await Task.sleep(for: .milliseconds(5))
        }
        XCTAssertEqual(calls, 1)
        XCTAssertEqual(controller.state?.preparedDocument?.key.collapsedHeadings,
                       [RevisionBriefCollapsibleHeadings.hardRule])
        controller.select(source: source, documentID: "doc")
        XCTAssertEqual(calls, 1)
        let remounted = NavigatorBriefPreviewController(cache: cache)
        remounted.select(source: source, documentID: "doc")
        XCTAssertNotNil(remounted.state?.preparedDocument, "warm remount must be synchronous")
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

    func testAutomaticBriefFoldingUsesOnlyStructuralHeadings() {
        let hard = RevisionBriefCollapsibleHeadings.hardRule
        for source in ["```\n# \(hard)\n```", "Ordinary text: \(hard)", "# HARD RULE: no punting"] {
            let prepared = PreparedMarkdownDocument.prepare(
                source: source, collapsedHeadings: [], baseURL: nil, automaticBriefFolding: true
            )
            XCTAssertTrue(prepared.key.collapsedHeadings.isEmpty)
            XCTAssertFalse(prepared.chunks.contains {
                if case .collapsible = $0 { return true }
                return false
            })
        }
    }

    func testPreparedMarkdownCollapsesHardRuleAndPreservesFindings() {
        let source = RevisionBriefCaptureFixture.engineShaped
        let collapsed: Set<String> = [RevisionBriefCollapsibleHeadings.hardRule]

        let prepared = PreparedMarkdownDocument.prepare(
            source: source,
            collapsedHeadings: [],
            baseURL: nil,
            automaticBriefFolding: true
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

    func testBriefPreviewControllerKeepsReadyDocumentForSameDocumentUpdates() async throws {
        let cache = PreparedMarkdownCache(maxEntries: 8, maxTotalBytes: 1024 * 1024)
        var loadCalls = 0
        let controller = NavigatorBriefPreviewController(cache: cache) { key in
            await MainActor.run {
                loadCalls += 1
                return PreparedMarkdownDocument.prepare(source: key.source, collapsedHeadings: [], baseURL: nil)
            }
        }
        func waitUntil(_ label: String, predicate: () -> Bool) async throws {
            let deadline = Date().addingTimeInterval(5)
            while !predicate(), Date() < deadline {
                try await Task.sleep(for: .milliseconds(5))
            }
            XCTAssertTrue(predicate(), "Timed out waiting for \(label)")
        }
        let v1 = PreparedMarkdownKey(source: "# Brief\n\nOne.", collapsedHeadings: [], baseURL: nil)
        let v2 = PreparedMarkdownKey(source: "# Brief\n\nTwo.", collapsedHeadings: [], baseURL: nil)
        let other = PreparedMarkdownKey(source: "# Other\n\nThree.", collapsedHeadings: [], baseURL: nil)

        // Cold selection shows loading, then ready.
        controller.select(v1, documentID: "doc")
        XCTAssertTrue(controller.state?.isLoading == true)
        try await waitUntil("v1 ready") { controller.state?.preparedDocument?.key == v1 }

        // Same-document source change keeps v1 on screen until v2 is ready.
        controller.select(v2, documentID: "doc")
        XCTAssertEqual(controller.state?.preparedDocument?.key, v1)
        try await waitUntil("v2 ready") { controller.state?.preparedDocument?.key == v2 }

        // A different document goes straight to loading with no stale content.
        controller.select(other, documentID: "other")
        XCTAssertTrue(controller.state?.isLoading == true)
        XCTAssertNil(controller.state?.preparedDocument)
        try await waitUntil("other ready") { controller.state?.preparedDocument?.key == other }

        // Warm switch back is a synchronous cache hit with no further loads.
        let calls = loadCalls
        controller.select(v2, documentID: "doc")
        XCTAssertEqual(controller.state?.preparedDocument?.key, v2)
        XCTAssertEqual(loadCalls, calls)
    }
}
