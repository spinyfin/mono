import AppKit
import DiffModel
import DiffViewer
import SwiftUI
import XCTest

@MainActor
final class FontWarmUpTests: XCTestCase {
    func testColdFontSizesWarmUpOnceOnMainActorAcrossConcurrentSurfaces() async throws {
        var completions: [CGFloat: Int] = [:]
        let previousObserver = LineText.onWarmUpCompleted
        defer { LineText.onWarmUpCompleted = previousObserver }
        LineText.onWarmUpCompleted = { size in
            MainActor.assertIsolated()
            XCTAssertTrue(Thread.isMainThread)
            completions[size, default: 0] += 1
        }

        let document = diffDocument(addedFile("greeting.swift", lines: ["print(\"hello\")"]))
        for iteration in 0..<40 {
            var theme = DiffTheme.system
            theme.fontSize = 12 + CGFloat(iteration + 1) / 1000
            // Earlier tests (or a repeated invocation) must not consume this round's cold path.
            while LineText.warmedFontSizes.contains(theme.fontSize) {
                theme.fontSize += 0.000001
            }
            let size = theme.fontSize
            XCTAssertFalse(LineText.warmedFontSizes.contains(size))
            let windows = (0..<6).map { _ in
                let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 760),
                                      styleMask: [.titled], backing: .buffered, defer: false)
                window.isReleasedWhenClosed = false
                window.contentView = NSHostingView(rootView: DiffView(document: document, theme: theme))
                window.contentView?.layoutSubtreeIfNeeded()
                return window
            }
            defer { windows.forEach { $0.close() } }

            // View creation alone is insufficient: wait until both font draws have finished.
            let deadline = ContinuousClock.now.advanced(by: .seconds(5))
            while completions[size] == nil, ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(5))
            }
            XCTAssertEqual(completions[size], 1, "Cold warm-up must finish exactly once")

            // Calls from outside the actor must hop to it and retain per-size deduplication.
            let requests = (0..<6).map { _ in
                Task.detached { await LineText.warmUp(fontSize: size) }
            }
            for request in requests { await request.value }
            XCTAssertEqual(completions[size], 1, "Repeated requests must not draw again")
        }
    }
}
