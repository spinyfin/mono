import AppKit
import DiffModel
import DiffViewer
import SwiftUI
import XCTest

@MainActor
final class FontWarmUpTests: XCTestCase {
    func testQueuedColdWarmUpRequestsFinishAfterMainActorCreatesSurfaces() async {
        var size: CGFloat = 13.001
        while LineText.warmedFontSizes.contains(size) { size += 0.000001 }
        let fontSize = size
        var completions = 0
        let previousObserver = LineText.onWarmUpCompleted
        defer { LineText.onWarmUpCompleted = previousObserver }
        LineText.onWarmUpCompleted = { warmedSize in
            MainActor.assertIsolated()
            XCTAssertTrue(Thread.isMainThread)
            if warmedSize == fontSize { completions += 1 }
        }

        let gate = WarmUpRequestGate()
        let requests = (0..<6).map { _ in
            Task.detached {
                await gate.arrive()
                await LineText.warmUp(fontSize: fontSize)
            }
        }
        await gate.waitForArrivals(6)
        var theme = DiffTheme.system
        theme.fontSize = fontSize
        // No suspension here: all six view initializers queue warm-up behind this
        // main-actor turn, while all six background callers wait at the gate.
        let surfaces = (0..<6).map { _ in DiffNSView(theme: theme) }
        XCTAssertEqual(completions, 0)
        XCTAssertFalse(LineText.warmedFontSizes.contains(fontSize))
        await gate.release()
        for request in requests { await request.value }
        XCTAssertEqual(completions, 1)
        XCTAssertTrue(LineText.warmedFontSizes.contains(fontSize))
        withExtendedLifetime(surfaces) {}
    }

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

/// Suspends callers without holding a thread or blocking the main actor.
private actor WarmUpRequestGate {
    private var arrivals: [CheckedContinuation<Void, Never>] = []
    private var ready: CheckedContinuation<Void, Never>?
    private var expected = 0

    func arrive() async {
        await withCheckedContinuation { continuation in
            arrivals.append(continuation)
            if arrivals.count == expected {
                ready?.resume()
                ready = nil
            }
        }
    }

    func waitForArrivals(_ count: Int) async {
        expected = count
        if arrivals.count == count { return }
        await withCheckedContinuation { ready = $0 }
    }

    func release() {
        for arrival in arrivals { arrival.resume() }
        arrivals.removeAll()
    }
}
