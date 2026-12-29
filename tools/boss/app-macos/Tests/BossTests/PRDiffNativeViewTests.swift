import AppKit
import os
import SwiftUI
import XCTest
@testable import Boss
#if canImport(DiffViewer)
import DiffModel
@testable import DiffViewer
#endif

@MainActor
final class PRDiffNativeViewTests: XCTestCase {
    func testSwitchDefaultsToAvailableRenderer() {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        #if canImport(DiffViewer)
        XCTAssertTrue(model.isNativeDiffViewerEnabled)
        #else
        XCTAssertFalse(model.isNativeDiffViewerEnabled)
        #endif
    }

    #if canImport(DiffViewer)
    func testAdapterPreservesRenameAndLineNumbers() throws {
        let file = PRDiffFile(path: "new.swift", additions: 1, deletions: 1, status: "renamed",
                              omissionReason: nil, patch: "@@ -7,2 +9,2 @@\n same\n-old\n+new",
                              previousPath: "old.swift")
        let document = PRDiffDocumentAdapter.document(snapshot([file]))
        let parsed = try XCTUnwrap(document.files.first)
        XCTAssertEqual(PRDiffDocumentAdapter.fileID(file), parsed.id)
        XCTAssertEqual(parsed.id, DiffFileID(oldPath: "old.swift", newPath: "new.swift"))
        XCTAssertEqual(parsed.status, .renamed)
        XCTAssertNil(parsed.error)
        let lines = try XCTUnwrap(parsed.hunks.first).lines
        XCTAssertEqual(lines.map(\.oldLineNumber), [7, 8, nil])
        XCTAssertEqual(lines.map(\.newLineNumber), [9, nil, 10])
        XCTAssertEqual(lines.map { document.text(in: $0.byteRange) }, ["same", "old", "new"])
    }

    func testARenameWithoutEditsShowsBothPathsAndARenameNotice() throws {
        let file = PRDiffFile(path: "new.swift", additions: 0, deletions: 0, status: "renamed",
                              omissionReason: nil, patch: nil, previousPath: "old.swift")
        XCTAssertEqual(prDiffFileListTitle(file), "old.swift → new.swift")
        let parsed = try XCTUnwrap(PRDiffDocumentAdapter.document(snapshot([file])).files.first)
        XCTAssertEqual(parsed.status, .renamed)
        XCTAssertNil(parsed.unavailable)
        XCTAssertTrue(parsed.hunks.isEmpty)
        XCTAssertEqual(parsed.id, DiffFileID(oldPath: "old.swift", newPath: "new.swift"))
    }

    func testARenameWithEditsKeepsThePatchAndBothPaths() throws {
        let file = PRDiffFile(path: "new.swift", additions: 1, deletions: 1, status: "renamed",
                              omissionReason: nil, patch: "@@ -1 +1 @@\n-old\n+new",
                              previousPath: "old.swift")
        XCTAssertEqual(prDiffFileListTitle(file), "old.swift → new.swift")
        let parsed = try XCTUnwrap(PRDiffDocumentAdapter.document(snapshot([file])).files.first)
        XCTAssertEqual(parsed.status, .renamed)
        XCTAssertNil(parsed.unavailable)
        XCTAssertEqual(parsed.hunks.count, 1)
        XCTAssertEqual(parsed.id, DiffFileID(oldPath: "old.swift", newPath: "new.swift"))
    }

    func testUnavailableFilesKeepBossExplanationEvenWithPartialPatch() throws {
        for reason in [nil, "binary", "oversized", "incomplete", "future-reason"] as [String?] {
            let file = PRDiffFile(path: "asset", additions: 0, deletions: 0, status: "added",
                                  omissionReason: reason, patch: reason == nil ? nil : "@@ partial",
                                  previousPath: nil)
            let parsed = try XCTUnwrap(PRDiffDocumentAdapter.document(snapshot([file])).files.first)
            XCTAssertEqual(parsed.unavailable?.message, file.placeholder)
            XCTAssertEqual(parsed.unavailable?.canCompute, reason == "oversized" || reason == "incomplete")
            XCTAssertNil(parsed.id.oldPath)
            XCTAssertNil(parsed.error)
        }
        let removed = PRDiffFile(path: "old", additions: 0, deletions: 1, status: "removed",
                                 omissionReason: nil, patch: "@@ -1 +0,0 @@\n-old", previousPath: nil)
        let parsed = try XCTUnwrap(PRDiffDocumentAdapter.document(snapshot([removed])).files.first)
        XCTAssertEqual(parsed.status, .deleted)
        XCTAssertNil(parsed.id.newPath)
        XCTAssertNil(parsed.error)
        XCTAssertEqual(PRDiffDocumentAdapter.path(for: parsed.id, in: [removed]), removed.path)
    }

    func testOpenSurfacesSwitchBothWaysAndRememberLayoutWithoutReloading() async throws {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.featureFlags = [flag(true)]
        let diff = PRDiffComponentScene.snapshot(state: "files")
        let reader = model.prDiffs.reader(for: diff.prUrl)
        var fetches = 0
        model.engine.outboundRecorder = { payload in
            guard payload["type"] as? String == "get_pr_diff" else { return }
            fetches += 1
        }
        let prior = BossDefaults.store.object(forKey: PRDiffLayout.preferenceKey)
        defer { BossDefaults.store.set(prior, forKey: PRDiffLayout.preferenceKey) }
        BossDefaults.store.set(PRDiffLayout.sideBySide.rawValue, forKey: PRDiffLayout.preferenceKey)
        let windows = (0..<2).map { _ in
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                                  styleMask: [.titled], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = NSHostingView(rootView: PRDiffView(model: model, url: diff.prUrl))
            return window
        }
        defer { windows.forEach { $0.close() } }
        try await waitUntil { reader.requestID != nil }
        reader.receive(diff, requestID: try XCTUnwrap(reader.requestID))
        try await waitUntil { windows.allSatisfy { self.nativeView($0.contentView) != nil } }
        XCTAssertTrue(windows.allSatisfy { nativeView($0.contentView)?.mode == .sideBySide })
        XCTAssertTrue(windows.allSatisfy { nativeView($0.contentView)?.document?.files.count == diff.files.count })
        let highlighters = windows.compactMap { nativeView($0.contentView)?.highlighter.map { $0 as AnyObject } }
        XCTAssertEqual(highlighters.count, 2)
        XCTAssertTrue(highlighters[0] === highlighters[1])
        XCTAssertTrue(highlighters[0] === (PRDiffHighlighter.shared as AnyObject))
        let initialFetches = fetches
        model.setFeatureFlag(name: "native_diff_viewer", enabled: false)
        try await waitUntil { windows.allSatisfy { self.nativeView($0.contentView) == nil } }
        model.setFeatureFlag(name: "native_diff_viewer", enabled: true)
        try await waitUntil { windows.allSatisfy { self.nativeView($0.contentView) != nil } }
        XCTAssertTrue(windows.allSatisfy { nativeView($0.contentView)?.mode == .sideBySide })
        XCTAssertEqual(fetches, initialFetches)
        XCTAssertEqual(reader.state, .loaded(diff))

        // The shared preference updates already-open surfaces without fetching again.
        BossDefaults.store.set(PRDiffLayout.unified.rawValue, forKey: PRDiffLayout.preferenceKey)
        try await waitUntil { windows.allSatisfy { self.nativeView($0.contentView)?.mode == .unified } }
        XCTAssertEqual(fetches, initialFetches)

        // A new snapshot for the same path must replace the native document.
        reader.load(refresh: true) { _, _ in "refresh" }
        let replacement = PRDiffFile(path: diff.files[0].path, additions: 1, deletions: 0,
                                     status: "added", omissionReason: nil,
                                     patch: "@@ -0,0 +1 @@\n+replacement", previousPath: nil)
        reader.receive(snapshot([replacement]), requestID: "refresh")
        try await waitUntil {
            windows.allSatisfy { window in
                guard let document = self.nativeView(window.contentView)?.document else { return false }
                return String(decoding: document.bytes, as: UTF8.self).contains("replacement")
            }
        }
    }

    /// Opens batches of concurrent diff views to exercise font warm-up alongside
    /// SwiftUI updates (`DiffMetrics.init(fontSize:)` → CoreText `TAttributes::ApplyFont`).
    func testRepeatedConcurrentDiffSurfacesDoNotCrashDuringFontWarmUp() async throws {
        let progress = WarmUpProgress()
        let previousObserver = FontWarmUpTrace.observer
        FontWarmUpTrace.observer = { surface, size, phase in
            progress.warmUp(surface: surface, fontSize: size, phase: phase)
        }
        defer { FontWarmUpTrace.observer = previousObserver }
        progress.record("snapshot.begin")
        let diff = snapshot([tallFile("tools/boss/app-macos/Sources/Greeting.swift")])
        for iteration in 0..<40 {
            progress.iteration = iteration
            progress.record("iteration.begin")
            let windows = (0..<6).map { surface in
                progress.record("window.begin", surface: "window-\(surface)")
                let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 760),
                                      styleMask: [.titled], backing: .buffered, defer: false)
                window.isReleasedWhenClosed = false
                progress.record("hosting.begin", surface: "window-\(surface)")
                let host = NSHostingView(rootView: PRDiffContent(
                    url: diff.prUrl, state: .loaded(diff), nativeViewerEnabled: true, refresh: {}
                ))
                progress.record("attach.begin", surface: "window-\(surface)")
                window.contentView = host
                progress.record("window.ready", surface: "window-\(surface)")
                return window
            }
            defer {
                for (surface, window) in windows.enumerated() {
                    progress.record("close.begin", surface: "window-\(surface)")
                    window.close()
                    progress.record("close.end", surface: "window-\(surface)")
                }
                progress.record("iteration.end")
            }
            progress.record("native-views.wait.begin")
            try await waitUntil { windows.allSatisfy { self.nativeView($0.contentView) != nil } }
            progress.record("native-views.wait.end")
            for (surface, window) in windows.enumerated() {
                let native = try XCTUnwrap(nativeView(window.contentView))
                progress.record("native-view.found", surface: progress.name(ObjectIdentifier(native)),
                                detail: "window=\(surface)")
                progress.record("layout.begin", surface: "window-\(surface)")
                window.contentView?.layoutSubtreeIfNeeded()
                progress.record("layout.end", surface: "window-\(surface)")
            }
            // Finding an NSView does not mean its queued warm-up has run.
            progress.record("warm-up.wait.begin")
            try await waitUntil { progress.pending.isEmpty }
            progress.record("warm-up.wait.end")
        }
        progress.record("test.completed")
    }

    /// Direct stderr writes survive a killed runner without stdout buffering or
    /// unified-log collection. Native ids remain correlated with their window.
    private final class WarmUpProgress {
        var iteration = -1
        var pending: Set<ObjectIdentifier> = []
        private var names: [ObjectIdentifier: String] = [:]
        private var nextSurface = 0

        func name(_ surface: ObjectIdentifier) -> String { names[surface] ?? "unknown" }

        func warmUp(surface: ObjectIdentifier?, fontSize: CGFloat, phase: String) {
            MainActor.assertIsolated()
            if let surface {
                if phase == "surface.metrics.begin" {
                    names[surface] = "native-\(nextSurface)"
                    nextSurface += 1
                }
                if phase == "warm-up.scheduled" { pending.insert(surface) }
                if phase == "warm-up.completed" || phase == "warm-up.cached" {
                    pending.remove(surface)
                }
            }
            record(phase, surface: surface.map(name) ?? "shared", detail: "font=\(fontSize)")
            if phase == "context.unavailable" { XCTFail("Font warm-up could not create a bitmap context") }
        }

        func record(_ phase: String, surface: String = "batch", detail: String = "") {
            let line = "DIFF_FONT_WARMUP iteration=\(iteration) surface=\(surface) phase=\(phase) \(detail)\n"
            FileHandle.standardError.write(Data(line.utf8))
        }
    }

    func testLayoutPickerHidesTitleKeepsAccessibilityAndSwitchesLayout() async throws {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.featureFlags = [flag(true)]
        let longPath = "tools/boss/app-macos/Sources/Very/Deeply/Nested/Directory/Structure/Greeting.swift"
        let diff = snapshot([tallFile(longPath)])
        let reader = model.prDiffs.reader(for: diff.prUrl)
        let prior = BossDefaults.store.object(forKey: PRDiffLayout.preferenceKey)
        defer { BossDefaults.store.set(prior, forKey: PRDiffLayout.preferenceKey) }
        BossDefaults.store.set(PRDiffLayout.unified.rawValue, forKey: PRDiffLayout.preferenceKey)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: PRDiffView(model: model, url: diff.prUrl))
        defer { window.close() }
        try await waitUntil { reader.requestID != nil }
        reader.receive(diff, requestID: try XCTUnwrap(reader.requestID))
        try await waitUntil { self.nativeView(window.contentView) != nil }
        window.contentView?.layoutSubtreeIfNeeded()

        let control = try XCTUnwrap(segmentedControl(in: window.contentView))
        XCTAssertLessThanOrEqual(control.frame.height, 36)
        XCTAssertEqual((0..<control.segmentCount).map { control.label(forSegment: $0) },
                       ["Unified", "Side by side"])
        XCTAssertFalse((control.label(forSegment: 0) ?? "").contains("\n"))
        XCTAssertFalse((control.label(forSegment: 1) ?? "").contains("\n"))
        let axLabel = AccessibilityTestHelpers.withAccessibilityTree {
            AccessibilityTestHelpers.findIdentifier("pr-diff-layout", in: window.contentView as Any)
                .flatMap(AccessibilityTestHelpers.label(of:))
            ?? control.accessibilityLabel()
        }
        XCTAssertEqual(axLabel, "Diff layout")
        XCTAssertEqual(nativeView(window.contentView)?.mode, .unified)

        control.selectedSegment = 1
        if let action = control.action, let target = control.target {
            _ = target.perform(action, with: control)
        } else {
            XCTFail("Layout picker has no target/action")
        }
        try await waitUntil { self.nativeView(window.contentView)?.mode == .sideBySide }
        XCTAssertEqual(BossDefaults.store.string(forKey: PRDiffLayout.preferenceKey),
                       PRDiffLayout.sideBySide.rawValue)
    }

    func testMovesFlagClearsTheOverlayWithoutReloadingTheDocument() async throws {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.featureFlags = [flag(true), movesFlag(true)]
        let diff = PRDiffComponentScene.snapshot(state: "moves")
        let reader = model.prDiffs.reader(for: diff.prUrl)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: PRDiffView(model: model, url: diff.prUrl))
        defer { window.close() }
        try await waitUntil { reader.requestID != nil }
        reader.receive(diff, requestID: try XCTUnwrap(reader.requestID))
        try await waitUntil { self.nativeView(window.contentView)?.moves.isEmpty == false }
        let paths = nativeView(window.contentView)?.document?.files.map(\.id)
        model.setFeatureFlag(name: "native_diff_moves", enabled: false)
        try await waitUntil { self.nativeView(window.contentView)?.moves.isEmpty == true }
        XCTAssertEqual(nativeView(window.contentView)?.document?.files.map(\.id), paths)
        XCTAssertNotNil(nativeView(window.contentView))
    }
    func testSelectingAFileScrollsTheSharedDocumentAndScrollingUpdatesSelection() async throws {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.featureFlags = [flag(true)]
        let first = tallFile("first.swift")
        let second = tallFile("second.swift")
        let diff = snapshot([first, second])
        let reader = model.prDiffs.reader(for: diff.prUrl)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: PRDiffView(model: model, url: diff.prUrl))
        defer { window.close() }
        try await waitUntil { reader.requestID != nil }
        reader.receive(diff, requestID: try XCTUnwrap(reader.requestID))
        try await waitUntil {
            self.nativeView(window.contentView)?.document?.files.count == 2
        }
        let firstID = PRDiffDocumentAdapter.fileID(first)
        let secondID = PRDiffDocumentAdapter.fileID(second)
        XCTAssertEqual(nativeView(window.contentView)?.visibleFile, firstID)

        try pressFileRow(in: window, path: second.path)
        // Native scrolling is synchronous; its SwiftUI notification and the
        // accessibility-tree update are deferred. Observe the complete result.
        try await waitUntil {
            self.nativeView(window.contentView)?.visibleFile == secondID
                && self.selectedFilePath(in: window) == second.path
        }
        XCTAssertEqual(selectedFilePath(in: window), second.path)

        try XCTUnwrap(nativeView(window.contentView)).scroll(to: firstID)
        try await waitUntil { self.nativeView(window.contentView)?.visibleFile == firstID }
        try await waitUntil { self.selectedFilePath(in: window) == first.path }
    }

    func testOversizedFileHeaderSaysTheDiffWasComputed() async throws {
        let file = PRDiffFile(path: "Sources/Greeting.swift", additions: 1, deletions: 1,
                              status: "modified", omissionReason: "oversized", patch: nil, previousPath: nil)
        let diff = snapshot([file])
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView:
            PRDiffContent(url: diff.prUrl, state: .loaded(diff), nativeViewerEnabled: true,
                          contentsOverride: ComputedSides(), refresh: {}))
        defer { window.close() }
        try await waitUntil {
            self.spokenHeaders(in: window).contains { $0.contains("Computed from file contents") }
        }
    }

    func testOversizedFileComputesFromTheRealContentsProvider() async throws {
        let file = PRDiffFile(path: "Sources/Greeting.swift", additions: 1, deletions: 1,
                              status: "modified", omissionReason: "oversized", patch: nil, previousPath: nil)
        let diff = snapshot([file])
        let provider = PRFileContentsProvider(limits: .init(
            inFlight: 6, deadline: .seconds(5), maxAttempts: 1, backoff: .milliseconds(1)
        ))
        var requestedSides: [String] = []
        provider.send = { query, id in
            requestedSides.append(query.sides)
            provider.receive(
                PRFileContents(prUrl: diff.prUrl, baseSha: diff.baseSha, headSha: diff.headSha,
                               path: query.path, mergeBaseSha: "merge",
                               old: .text("struct Greeting {\n    let message = \"Hello\"\n}\n"),
                               new: .text("struct Greeting {\n    let message = \"Welcome\"\n}\n")),
                requestID: id
            )
            return id
        }
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView:
            PRDiffContent(url: diff.prUrl, state: .loaded(diff), nativeViewerEnabled: true,
                          contents: provider, refresh: {}))
        defer { window.close() }
        try await waitUntil {
            self.spokenHeaders(in: window).contains { $0.contains("Computed from file contents") }
        }
        XCTAssertEqual(requestedSides, ["both"])
    }

    func testRefreshAndClosingTheWindowCancelOutstandingContents() async throws {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.engine.simulateConnectedForTesting = true
        model.featureFlags = [flag(true)]
        model.executionsInFlightTaskIDs = ["task_viewer"]
        let file = PRDiffFile(path: "src/mod.swift", additions: 1, deletions: 1, status: "modified",
                              omissionReason: nil, patch: "@@ -1 +1 @@\n-a\n+b", previousPath: nil)
        let diff = snapshot([file])
        let reader = model.prDiffs.reader(for: diff.prUrl)
        let ids = OSAllocatedUnfairLock(initialState: [String]())
        model.prDiffs.contents.send = { _, id in
            ids.withLock { $0.append(id) }
            return id
        }
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 960, height: 760),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = NSHostingView(rootView: PRDiffView(model: model, url: diff.prUrl))
        try await waitUntil { reader.requestID != nil }
        reader.receive(diff, requestID: try XCTUnwrap(reader.requestID))
        try await waitUntil { self.nativeView(window.contentView) != nil && !ids.withLock { $0.isEmpty } }
        let firstIDs = ids.withLock { $0 }
        reader.load(refresh: true) { _, _ in "refresh" }
        try await waitUntil {
            if case .loading = reader.state { return true }
            return false
        }
        try await waitUntil { model.prDiffs.contents.pendingCount == 0 }
        for id in firstIDs {
            XCTAssertTrue(model.prDiffs.contents.fail("late work_error", requestID: id))
        }
        XCTAssertNil(model.workErrorMessage)
        XCTAssertEqual(model.executionsInFlightTaskIDs, ["task_viewer"])

        reader.receive(diff, requestID: "refresh")
        try await waitUntil { self.nativeView(window.contentView) != nil }
        try await waitUntil { ids.withLock { $0.count > firstIDs.count } }
        let live = ids.withLock { $0 }
        window.contentView = nil
        window.close()
        try await waitUntil { model.prDiffs.contents.pendingCount == 0 }
        for id in live {
            _ = model.prDiffs.contents.fail("late work_error", requestID: id)
        }
        XCTAssertNil(model.workErrorMessage)
        XCTAssertEqual(model.executionsInFlightTaskIDs, ["task_viewer"])
    }

    private func flag(_ enabled: Bool) -> FeatureFlag {
        FeatureFlag(name: "native_diff_viewer", description: "", category: "app",
                    defaultEnabled: true, enabled: enabled, capabilityPresent: nil)
    }

    private func movesFlag(_ enabled: Bool) -> FeatureFlag {
        FeatureFlag(name: "native_diff_moves", description: "", category: "app",
                    defaultEnabled: true, enabled: enabled, capabilityPresent: nil)
    }

    private func snapshot(_ files: [PRDiffFile]) -> PRDiffSnapshot {
        PRDiffSnapshot(prUrl: "https://github.com/spinyfin/mono/pull/4929", baseSha: "base",
                       headSha: "head", fetchedAt: "2026-12-17T15:00:00Z", files: files)
    }

    private func nativeView(_ view: NSView?) -> DiffNSView? {
        guard let view else { return nil }
        if let native = view as? DiffNSView { return native }
        return view.subviews.lazy.compactMap { self.nativeView($0) }.first
    }

    private func segmentedControl(in view: NSView?) -> NSSegmentedControl? {
        guard let view else { return nil }
        if let control = view as? NSSegmentedControl { return control }
        return view.subviews.lazy.compactMap { self.segmentedControl(in: $0) }.first
    }

    private struct SurfaceTimeout: Error {}

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(10)
        while !condition(), Date() < deadline { try await Task.sleep(for: .milliseconds(20)) }
        guard condition() else {
            XCTFail("Diff surface did not settle")
            throw SurfaceTimeout()
        }
    }

    private func tallFile(_ path: String) -> PRDiffFile {
        var lines = ["@@ -1,40 +1,40 @@"]
        for index in 1...40 { lines.append(" line \(index)") }
        return PRDiffFile(path: path, additions: 0, deletions: 0, status: "modified",
                          omissionReason: nil, patch: lines.joined(separator: "\n"), previousPath: nil)
    }

    private func pressFileRow(in window: NSWindow, path: String) throws {
        let identifier = "pr-diff-file:\(path)"
        let pressed = AccessibilityTestHelpers.withAccessibilityTree {
            guard let root = window.contentView,
                  let row = AccessibilityTestHelpers.findIdentifier(identifier, in: root) else {
                return false
            }
            return AccessibilityTestHelpers.performPress(row)
        }
        XCTAssertTrue(pressed, "Could not press file row \(path)")
    }

    private func selectedFilePath(in window: NSWindow) -> String? {
        AccessibilityTestHelpers.withAccessibilityTree {
            guard let root = window.contentView else { return nil }
            return AccessibilityTestHelpers.findFirst(in: root) {
                AccessibilityTestHelpers.identifier(of: $0)?.hasPrefix("pr-diff-file:") == true
                    && AccessibilityTestHelpers.isSelected($0)
            }.flatMap { AccessibilityTestHelpers.identifier(of: $0)?.split(separator: ":").last.map(String.init) }
        }
    }

    private func spokenHeaders(in window: NSWindow) -> [String] {
        AccessibilityTestHelpers.withAccessibilityTree {
            guard let root = window.contentView else { return [] }
            var labels: [String] = []
            var stack: [NSObject] = [root]
            while let node = stack.popLast() {
                if let label = AccessibilityTestHelpers.label(of: node) { labels.append(label) }
                for child in AccessibilityTestHelpers.children(of: node) {
                    if let object = child as? NSObject { stack.append(object) }
                }
            }
            return labels
        }
    }

    private struct ComputedSides: DiffContentProvider {
        func contents(for _: DiffFileID, needing _: DiffSides) async throws -> DiffFileContents {
            DiffFileContents(
                old: Data("struct Greeting {\n    let message = \"Hello\"\n}\n".utf8),
                new: Data("struct Greeting {\n    let message = \"Welcome\"\n}\n".utf8)
            )
        }
    }
    #endif
}
