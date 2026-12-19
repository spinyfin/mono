import AppKit
import SwiftUI
import XCTest
@testable import Boss
#if canImport(DiffViewer)
import DiffModel
import DiffViewer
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
            XCTAssertEqual(parsed.unavailable?.canCompute, false)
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
        try await waitUntil { self.nativeView(window.contentView)?.visibleFile == secondID }
        XCTAssertEqual(selectedFilePath(in: window), second.path)

        try XCTUnwrap(nativeView(window.contentView)).scroll(to: firstID)
        try await waitUntil { self.nativeView(window.contentView)?.visibleFile == firstID }
        try await waitUntil { self.selectedFilePath(in: window) == first.path }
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

    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(10)
        while !condition(), Date() < deadline { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertTrue(condition(), "Diff surface did not settle")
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
    #endif
}
