import AppKit
import SwiftUI
import Textual
import XCTest
@testable import Boss

/// Shared helpers for the split large-message render XCTest bundles.
/// All timing output goes to unbuffered stderr with `LARGE_MESSAGE_RENDER_TIMING`
/// so a run killed at the 60 s target limit still shows the active phase or wait.
@MainActor
enum CoordinatorLargeMessageRenderTestSupport {
    static func message(id: String, seq: UInt64, text: String) -> CoordinatorChatItem {
        CoordinatorChatItem(id: id, seq: seq, updatedSeq: seq, tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(role: .coordinator, text: text,
                clientMessageId: nil, messageId: nil, sender: nil)))
    }

    static func visibleInk(in host: NSView, scroll: NSScrollView) throws -> Int {
        // Capture through the window's frame view. Caching the nested scroll
        // view alone misses SwiftUI's drawing, even for a small message.
        // Inset the transcript viewport to exclude card borders and chrome.
        let frameView = try XCTUnwrap(host.superview)
        let rect = frameView.convert(scroll.contentView.bounds, from: scroll.contentView)
            .insetBy(dx: 40, dy: 40)
        let bitmap = try XCTUnwrap(frameView.bitmapImageRepForCachingDisplay(in: rect))
        frameView.cacheDisplay(in: rect, to: bitmap)
        return try darkPixelCount(bitmap)
    }

    /// Waits for the transcript to show what was just applied: the document
    /// has changed from `height`, the viewport has reached its new tail (unless
    /// the reader is browsing history), and neither has moved for a quiet
    /// period. It only runs the run loop. Unlike `settle`, it never asks for
    /// layout, which could repair the same missing layout that resizing repairs.
    /// Lazy height estimates can shrink when rows are realized. Time out on
    /// stalled geometry, rather than counting active layout work against the
    /// quiet period. Each wait also has a 30-second absolute deadline.
    static func waitForTranscript(
        in host: NSView,
        model: CoordinatorChatModel,
        changedFrom height: CGFloat,
        timeout: TimeInterval = 3,
        atTail: Bool = true,
        requiredRowID: String? = nil,
        timing: LargeMessageRenderPhaseTimer,
        settleDiagnostics: inout [String],
        file: StaticString = #filePath,
        line: UInt = #line
    ) throws -> NSScrollView {
        let waitStarted = ContinuousClock.now
        let started = Date()
        var progress = LargeMessageTranscriptSettleProgress()
        var lastProgressReport: TimeInterval = 0
        var samples: [String] = []
        var outcome = "stalled-geometry"
        fputs("LARGE_MESSAGE_RENDER_TIMING test=\(timing.test) phase=wait_start wait=transcript_\(line) "
            + "line=\(line) test_ms=\(timing.elapsedMs) at_tail=\(atTail) changed_from=\(height) "
            + "\(scrollStateDescription(in: host))\n", stderr)
        defer {
            let waitMs = LargeMessageRenderPhaseTimer.milliseconds(ContinuousClock.now - waitStarted)
            fputs("LARGE_MESSAGE_RENDER_TIMING test=\(timing.test) phase=wait_end wait=transcript_\(line) "
                + "line=\(line) wait_ms=\(waitMs) test_ms=\(timing.elapsedMs) outcome=\(outcome) "
                + "at_tail=\(atTail) changed_from=\(height) \(scrollStateDescription(in: host))\n", stderr)
            let follow = model.followState
            let diagnostic = "LARGE_MESSAGE_SETTLE_DIAG test=\(timing.test) wait=\(line) reason=\(outcome) "
                + "atTail=\(atTail) changedFrom=\(height) quiet=\(Date().timeIntervalSince(started) - progress.changedAt) "
                + "following=\(follow.isFollowing) user=\(follow.isUserScrollInProgress) "
                + "pendingTail=\(follow.pendingTailRealizationID ?? "nil") "
                + "pendingJump=\(String(describing: model.pendingScrollJump)) "
                + "samples=[\(samples.joined(separator: "; "))]"
            settleDiagnostics.append(diagnostic)
            if settleDiagnostics.count > 32 { settleDiagnostics.removeFirst() }
            if !outcome.hasPrefix("changed-and-quiet") { fputs(diagnostic + "\n", stderr) }
        }
        repeat {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            if progress.failureReason(at: Date().timeIntervalSince(started), timeout: timeout) == "absolute-deadline" {
                outcome = "absolute-deadline"
                break
            }
            guard let scroll = CoordinatorChatFollowFixture.findScroll(in: host),
                  let document = scroll.documentView else { continue }
            let next = (visible: scroll.documentVisibleRect, height: document.frame.height)
            let elapsed = Date().timeIntervalSince(started)
            if progress.record(visible: next.visible, height: next.height, at: elapsed) {
                let follow = model.followState
                samples.append("t=\(Date().timeIntervalSince(started)) visible=\(next.visible) "
                    + "height=\(next.height) distance=\(next.height - next.visible.maxY) "
                    + "following=\(follow.isFollowing) user=\(follow.isUserScrollInProgress) "
                    + "pendingTail=\(follow.pendingTailRealizationID ?? "nil") "
                    + "pendingJump=\(String(describing: model.pendingScrollJump))")
                if samples.count > 24 { samples.removeFirst() }
            }
            if requiredRowID.map({ model.followState.rowFrames[$0] != nil }) ?? true,
               next.height > 0, next.height != height, (!atTail || next.visible.maxY >= next.height - 1),
               progress.isQuiet(at: elapsed) {
                outcome = "changed-and-quiet" + (atTail ? "-at-tail" : "-scrollback")
                return scroll
            }
            if elapsed - lastProgressReport >= timeout, !progress.hasStalled(at: elapsed, timeout: timeout) {
                lastProgressReport = elapsed
                fputs("LARGE_MESSAGE_SETTLE_DIAG wait=\(line) reason=layout-progress "
                    + "sample=\(samples.last ?? "none")\n", stderr)
            }
            if let reason = progress.failureReason(at: elapsed, timeout: timeout) {
                outcome = reason
                break
            }
        } while true
        XCTFail("Transcript did not settle from height \(height): \(String(describing: progress.previous))",
                file: file, line: line)
        return try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
    }

    static func scrollStateDescription(in host: NSView) -> String {
        guard let scroll = CoordinatorChatFollowFixture.findScroll(in: host),
              let document = scroll.documentView else {
            return "scroll=missing"
        }
        return "visible=\(scroll.documentVisibleRect) doc_size=\(document.frame.size)"
    }

    /// Counts the dark pixels on every second row and column. Converting a
    /// color for every sample costs more than the rendering under test, mostly
    /// on a Retina display, so each distinct pixel value is converted once.
    static func darkPixelCount(_ bitmap: NSBitmapImageRep) throws -> Int {
        let data = try XCTUnwrap(bitmap.bitmapData)
        // The lookup below reads one packed four-byte pixel at a time.
        XCTAssertEqual(bitmap.bitsPerPixel, 32)
        XCTAssertFalse(bitmap.isPlanar)
        var isDark: [UInt32: Bool] = [:]
        var count = 0
        for y in stride(from: 0, to: bitmap.pixelsHigh, by: 2) {
            for x in stride(from: 0, to: bitmap.pixelsWide, by: 2) {
                let pixel = UnsafeRawPointer(data + y * bitmap.bytesPerRow + x * 4)
                    .loadUnaligned(as: UInt32.self)
                let dark: Bool
                if let known = isDark[pixel] {
                    dark = known
                } else {
                    let color = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB)
                    dark = color.map {
                        $0.alphaComponent > 0.9
                            && max($0.redComponent, $0.greenComponent, $0.blueComponent) < 0.5
                    } ?? false
                    isDark[pixel] = dark
                }
                if dark { count += 1 }
            }
        }
        return count
    }
}

/// Writes one `LARGE_MESSAGE_RENDER_TIMING` line as each test phase ends. It goes
/// to unbuffered stderr, so a run killed at the time limit still shows which
/// phase used the time.
struct LargeMessageRenderPhaseTimer {
    let test: String
    private let started = ContinuousClock.now
    private var phaseStarted: ContinuousClock.Instant

    var elapsedMs: Int64 {
        Self.milliseconds(ContinuousClock.now - started)
    }

    init(_ testCase: XCTestCase) {
        // `name` is "-[Module.Class testMethod]".
        test = String(testCase.name.split(separator: " ").last?.dropLast() ?? "unknown")
        phaseStarted = started
    }

    mutating func end(_ phase: String) {
        let now = ContinuousClock.now
        fputs("LARGE_MESSAGE_RENDER_TIMING test=\(test) phase=\(phase) "
            + "phase_ms=\(Self.milliseconds(now - phaseStarted)) test_ms=\(Self.milliseconds(now - started))\n", stderr)
        phaseStarted = now
    }

    static func milliseconds(_ duration: Duration) -> Int64 {
        duration.components.seconds * 1000 + duration.components.attoseconds / 1_000_000_000_000_000
    }
}

/// Progress clock for hosted layout waits. Replaying samples lets the test
/// control late measurement ordering without sleeps or machine contention.
struct LargeMessageTranscriptSettleProgress {
    private(set) var previous: (visible: NSRect, height: CGFloat)?
    private(set) var changedAt: TimeInterval = 0

    mutating func record(visible: NSRect, height: CGFloat, at time: TimeInterval) -> Bool {
        let next = (visible: visible, height: height)
        guard previous.map({ $0 != next }) ?? true else { return false }
        previous = next
        changedAt = time
        return true
    }

    func isQuiet(at time: TimeInterval) -> Bool { time - changedAt >= 0.25 }
    func hasStalled(at time: TimeInterval, timeout: TimeInterval) -> Bool { time - changedAt >= timeout }
    func failureReason(at time: TimeInterval, timeout: TimeInterval) -> String? {
        if time >= 30 { return "absolute-deadline" }
        return hasStalled(at: time, timeout: timeout) ? "stalled-geometry" : nil
    }
}