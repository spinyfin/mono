import AppKit
import Foundation
import os
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class AppIdleTypingWatchdogTests: XCTestCase {
    func testComposerTypingDoesNotInitializeSharedSpellChecker() throws {
        XCTAssertFalse(
            NSSpellChecker.sharedSpellCheckerExists,
            "fresh watchdog test process must start before NSSpellChecker is initialized"
        )
        let model = CoordinatorChatModel()
        let host = NSHostingView(
            rootView: CoordinatorChatComposer(model: model)
                .frame(maxHeight: .infinity, alignment: .bottom)
        )
        host.frame = NSRect(x: 0, y: 0, width: 420, height: 240)
        let window = NSWindow(
            contentRect: host.frame,
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }
        host.layoutSubtreeIfNeeded()

        let input = try XCTUnwrap(CoordinatorChatPerformanceFixture.textView(in: host))
        XCTAssertTrue(window.makeFirstResponder(input))
        XCTAssertFalse(input.isTextCheckingActive)
        XCTAssertNil(input.currentTextCheckingController())
        XCTAssertEqual(input.inlinePredictionType, .default)
        XCTAssertEqual(input.mathExpressionCompletionType, .default)
        XCTAssertEqual(input.writingToolsBehavior, .default)
        XCTAssertFalse(NSSpellChecker.sharedSpellCheckerExists)

        for character in "first keystroke and more" {
            input.insertText(String(character), replacementRange: input.selectedRange())
            host.layoutSubtreeIfNeeded()
        }
        input.setSelectedRange(NSRange(location: 5, length: 0))
        input.insertNewlineIgnoringFieldEditor(nil)
        input.deleteBackward(nil)
        host.layoutSubtreeIfNeeded()

        XCTAssertEqual(model.draft, "first keystroke and more")
        if #available(macOS 15.2, *) {
            let deadline = Date(timeIntervalSinceNow: 0.5)
            while input.writingToolsCoordinator == nil, Date() < deadline {
                RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.01))
            }
            XCTAssertNotNil(
                input.writingToolsCoordinator,
                "Writing Tools must remain available while textCheckingController is nil"
            )
        }
        XCTAssertFalse(
            NSSpellChecker.sharedSpellCheckerExists,
            "typing in the composer with text checking disabled must not initialize NSSpellChecker.shared"
        )
    }

    func testBlockedKeyCapturesInsertAndLayoutWhileWaiting() {
        for phase in ["insert", "layout"] {
            let release = DispatchSemaphore(value: 0)
            let emitted = OSAllocatedUnfairLock(initialState: [String]())
            let watchdog = AppIdleTypingWatchdog { line in
                print(line)
                fflush(stdout)
                let count = emitted.withLock { $0.append(line); return $0.count }
                if count == 3 {
                    // Keep blocking beyond another sampling interval to exercise
                    // the cap. Release comes from capture, not a scheduling guess.
                    DispatchQueue.global().asyncAfter(deadline: .now() + .milliseconds(350)) {
                        release.signal()
                    }
                }
            }
            // Inject the key operations so AppKit's own first-use work cannot
            // consume the capture quota before the deliberately blocked phase.
            // AppIdleTests separately exercises this wrapper with the composer.
            var input = ""
            var waitResult: DispatchTimeoutResult?
            let timing = watchdog.measure(key: 0) {
                if phase == "insert" { waitResult = blockComposerKey(release) }
                input.append("x")
            } layout: {
                if phase == "layout" { waitResult = blockComposerKey(release) }
            }
            let lines = watchdog.finish()
            XCTAssertEqual(waitResult, .success, "watchdog must release the blocked key after capture")
            XCTAssertEqual(input, "x")
            XCTAssertEqual(lines.count, 3, lines.joined(separator: "\n"))
            XCTAssertEqual(lines, emitted.withLock { $0 })
            XCTAssertGreaterThan(phase == "insert" ? timing.insertMs : timing.layoutMs, 600)
            for line in lines {
                XCTAssertTrue(line.hasPrefix("APPIDLE_TYPING_STALL key=0 phase=\(phase) "), line)
                XCTAssertTrue(line.contains("elapsed_ms="), line)
                XCTAssertTrue(line.contains("main_cpu_ms="), line)
                XCTAssertTrue(line.contains("run_state=3"), line) // TH_STATE_WAITING, before suspension.
                XCTAssertTrue(line.contains("semaphore_timedwait_trap"), line)
            }
        }
    }

    func testFastKeysAndIdleTimeDoNotCapture() async throws {
        let watchdog = AppIdleTypingWatchdog()
        var inserted = 0
        var laidOut = 0
        for key in 0..<26 {
            _ = watchdog.measure(key: key) { inserted += 1 } layout: { laidOut += 1 }
        }
        try await Task.sleep(for: .milliseconds(150))
        XCTAssertEqual(inserted, 26)
        XCTAssertEqual(laidOut, 26)
        XCTAssertTrue(watchdog.finish().isEmpty)
    }

    @inline(never)
    private func blockComposerKey(_ release: DispatchSemaphore) -> DispatchTimeoutResult {
        // Bounded even if capture is broken; no run-loop pumping on the target.
        release.wait(timeout: .now() + .seconds(5))
    }
}
