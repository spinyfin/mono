import AppKit
import CryptoKit
import Darwin
import XCTest

@testable import Boss

/// Unit pins for the agent-capture helpers.
///
/// Full-app e2e still covers the live chrome path
/// (`BOSS_SOCKET_PATH=… BOSS_ENGINE_AUTOSTART=0 bazel run
/// //tools/boss/app-macos:Boss -- --capture-to …`). Creating an
/// `NSWindow` + `cacheDisplay` from this XCTest host under the bazel
/// macOS runner segfaults (reproduced 4/4); the hermetic pin below
/// exercises `cacheDisplay` on a detached `NSView` hierarchy instead —
/// same AppKit paint path, no window host.
final class BossCaptureTests: XCTestCase {
    func testParseCaptureArgs() {
        let parsed = BossCaptureArgs.parse([
            "Boss",
            "--capture-to", "/tmp/shot.png",
            "--capture-after", "3",
        ])
        XCTAssertEqual(parsed.captureTo, "/tmp/shot.png")
        XCTAssertEqual(parsed.captureAfter, 3, accuracy: 0.001)
        XCTAssertTrue(parsed.isCaptureMode)

        let equals = BossCaptureArgs.parse([
            "Boss",
            "--capture-to=/tmp/eq.png",
            "--capture-after=1.5",
        ])
        XCTAssertEqual(equals.captureTo, "/tmp/eq.png")
        XCTAssertEqual(equals.captureAfter, 1.5, accuracy: 0.001)

        let empty = BossCaptureArgs.parse(["Boss"])
        XCTAssertNil(empty.captureTo)
        XCTAssertNil(empty.captureBriefMarkdown)
        XCTAssertNil(empty.captureAppearance)
        XCTAssertNil(empty.captureSize)
        XCTAssertFalse(empty.isCaptureMode)
        XCTAssertEqual(empty.captureAfter, BossCaptureArgs.defaultCaptureAfter, accuracy: 0.001)

        let chrome = BossCaptureArgs.parse([
            "Boss",
            "--capture-to=/tmp/chrome.png",
            "--capture-appearance=dark",
            "--capture-size=1600x720",
        ])
        XCTAssertEqual(chrome.captureAppearance, "dark")
        XCTAssertEqual(chrome.captureSize, CGSize(width: 1600, height: 720))
        XCTAssertEqual(chrome.nsAppearance?.name, .darkAqua)
        XCTAssertTrue(chrome.parseErrors.isEmpty)

        let chromeEquals = BossCaptureArgs.parse([
            "Boss",
            "--capture-appearance", "Light",
            "--capture-size", "1400x200",
        ])
        XCTAssertEqual(chromeEquals.captureAppearance, "light")
        XCTAssertEqual(chromeEquals.captureSize, CGSize(width: 1400, height: 200))
        XCTAssertEqual(chromeEquals.nsAppearance?.name, .aqua)
        XCTAssertTrue(chromeEquals.parseErrors.isEmpty)

        let uppercaseDark = BossCaptureArgs.parse([
            "Boss",
            "--capture-appearance=DARK",
        ])
        XCTAssertEqual(uppercaseDark.captureAppearance, "dark")
        XCTAssertEqual(uppercaseDark.nsAppearance?.name, .darkAqua)
        XCTAssertTrue(uppercaseDark.parseErrors.isEmpty)

        let briefFile = BossCaptureArgs.parse([
            "Boss",
            "--capture-to=/tmp/brief.png",
            "--capture-brief-markdown",
            "/tmp/engine-shaped.md",
        ])
        XCTAssertEqual(briefFile.captureBriefMarkdown, "/tmp/engine-shaped.md")
        let briefEquals = BossCaptureArgs.parse([
            "Boss",
            "--capture-brief-markdown=/tmp/eq.md",
        ])
        XCTAssertEqual(briefEquals.captureBriefMarkdown, "/tmp/eq.md")
    }

    func testParseCaptureArgsRejectsInvalidAppearanceAndSize() {
        for invalidSize in ["abc", "1600", "0x0", "1x1", "-100x200", "1600x", "x720", "1x2x3", "NaNx100", "infx100"] {
            let eq = BossCaptureArgs.parse(["Boss", "--capture-to=/tmp/out.png", "--capture-size=\(invalidSize)"])
            XCTAssertNil(eq.captureSize, "expected nil size for '\(invalidSize)'")
            XCTAssertEqual(eq.parseErrors.count, 1, "expected 1 parse error for '\(invalidSize)'")
            XCTAssertTrue(
                eq.parseErrors.first?.contains("--capture-size") == true,
                "expected --capture-size error for '\(invalidSize)', got: \(eq.parseErrors)"
            )

            let split = BossCaptureArgs.parse(["Boss", "--capture-to=/tmp/out.png", "--capture-size", invalidSize])
            XCTAssertNil(split.captureSize, "expected nil size for split '\(invalidSize)'")
            XCTAssertEqual(split.parseErrors.count, 1, "expected 1 parse error for split '\(invalidSize)'")
        }

        let missingSize = BossCaptureArgs.parse(["Boss", "--capture-to=/tmp/out.png", "--capture-size"])
        XCTAssertNil(missingSize.captureSize)
        XCTAssertEqual(missingSize.parseErrors.count, 1)
        XCTAssertTrue(missingSize.parseErrors.first?.contains("--capture-size") == true)

        for invalidAppearance in ["sepia", "auto", "system", ""] {
            let eq = BossCaptureArgs.parse([
                "Boss",
                "--capture-to=/tmp/out.png",
                "--capture-appearance=\(invalidAppearance)",
            ])
            XCTAssertNil(eq.captureAppearance, "expected nil appearance for '\(invalidAppearance)'")
            XCTAssertNil(eq.nsAppearance)
            XCTAssertEqual(eq.parseErrors.count, 1, "expected 1 parse error for '\(invalidAppearance)'")
            XCTAssertTrue(
                eq.parseErrors.first?.contains("--capture-appearance") == true,
                "expected --capture-appearance error for '\(invalidAppearance)', got: \(eq.parseErrors)"
            )

            let split = BossCaptureArgs.parse([
                "Boss",
                "--capture-to=/tmp/out.png",
                "--capture-appearance",
                invalidAppearance,
            ])
            XCTAssertNil(split.captureAppearance, "expected nil appearance for split '\(invalidAppearance)'")
            XCTAssertEqual(split.parseErrors.count, 1)
        }

        let missingAppearance = BossCaptureArgs.parse(["Boss", "--capture-to=/tmp/out.png", "--capture-appearance"])
        XCTAssertNil(missingAppearance.captureAppearance)
        XCTAssertEqual(missingAppearance.parseErrors.count, 1)
        XCTAssertTrue(missingAppearance.parseErrors.first?.contains("--capture-appearance") == true)

        let bothInvalid = BossCaptureArgs.parse([
            "Boss",
            "--capture-to=/tmp/out.png",
            "--capture-appearance=invalid",
            "--capture-size=abc",
        ])
        XCTAssertEqual(bothInvalid.parseErrors.count, 2)
    }

    func testSampleNonBlankPixelsDetectsSolidFill() {
        let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: 64,
            pixelsHigh: 64,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        )!
        // Mid blue via raw bytes (avoids setColor colour-space surprises).
        fill(rep, r: 30, g: 60, b: 200)
        let (nonBlank, total) = BossWindowCapture.sampleNonBlankPixels(rep)
        XCTAssertGreaterThan(total, 0)
        XCTAssertEqual(nonBlank, total)

        // Near-white must score zero non-blank.
        fill(rep, r: 250, g: 250, b: 250)
        let (whiteNonBlank, _) = BossWindowCapture.sampleNonBlankPixels(rep)
        XCTAssertEqual(whiteNonBlank, 0)

        // Near-black also zero.
        fill(rep, r: 5, g: 5, b: 5)
        let (blackNonBlank, _) = BossWindowCapture.sampleNonBlankPixels(rep)
        XCTAssertEqual(blackNonBlank, 0)
    }

    /// Pins the design contract that `cacheDisplay` paints real mid-tone
    /// content (including a badge-sized capsule region) into a bitmap —
    /// the same primitive the production capture path relies on — without
    /// constructing an `NSWindow` (which segfaults in this XCTest host).
    func testCacheDisplayOnDetachedViewProducesNonBlankBadgeRegion() {
        // Canvas large enough to mirror a toolbar strip; mid-blue fill is
        // "content" for sampleNonBlankPixels (not near-white / near-black).
        let root = SolidFillView(frame: NSRect(x: 0, y: 0, width: 320, height: 80))
        root.fillColor = NSColor(srgbRed: 0.12, green: 0.18, blue: 0.28, alpha: 1)

        // Badge-sized capsule region (~caption + horizontal/vertical padding
        // of the live "AGENT CAPTURE — isolated instance" toolbar badge).
        let badge = SolidFillView(frame: NSRect(x: 12, y: 24, width: 220, height: 28))
        badge.fillColor = NSColor(srgbRed: 0.95, green: 0.55, blue: 0.10, alpha: 1)
        root.addSubview(badge)

        root.layoutSubtreeIfNeeded()
        let bounds = root.bounds
        guard let rep = root.bitmapImageRepForCachingDisplay(in: bounds) else {
            XCTFail("bitmapImageRepForCachingDisplay returned nil")
            return
        }
        root.cacheDisplay(in: bounds, to: rep)

        let (nonBlank, total) = BossWindowCapture.sampleNonBlankPixels(rep)
        XCTAssertGreaterThan(total, 0, "sampler must visit pixels")
        let fraction = Double(nonBlank) / Double(total)
        // Production capture fails below 1% non-blank; a solid fill + badge
        // must clear that bar with room to spare.
        XCTAssertGreaterThan(
            fraction, 0.5,
            "cacheDisplay must paint mid-tone content (nonBlank fraction \(fraction))"
        )

        // Direct sample of the badge rect: every coarse-grid hit inside the
        // orange capsule must be non-white (the live capture badge is the
        // only chrome we can rely on under the glass-control blanking bug).
        let badgeNonWhite = countNonWhiteInRegion(
            rep,
            rect: NSRect(x: 12, y: 24, width: 220, height: 28)
        )
        XCTAssertGreaterThan(
            badgeNonWhite, 0,
            "badge-sized region must contain non-white pixels after cacheDisplay"
        )
    }

    private func fill(_ rep: NSBitmapImageRep, r: UInt8, g: UInt8, b: UInt8) {
        guard let bytes = rep.bitmapData else {
            XCTFail("bitmapData nil")
            return
        }
        let spp = rep.samplesPerPixel
        let bpr = rep.bytesPerRow
        for y in 0..<rep.pixelsHigh {
            for x in 0..<rep.pixelsWide {
                let o = y * bpr + x * spp
                bytes[o] = r
                bytes[o + 1] = g
                bytes[o + 2] = b
                if spp >= 4 { bytes[o + 3] = 255 }
            }
        }
    }

    /// Count coarse-grid samples inside `rect` that are not near-white.
    private func countNonWhiteInRegion(_ rep: NSBitmapImageRep, rect: NSRect) -> Int {
        let spp = rep.samplesPerPixel
        let bpr = rep.bytesPerRow
        guard let bytes = rep.bitmapData, spp >= 3, bpr > 0 else { return 0 }
        let x0 = max(0, Int(rect.minX.rounded(.down)))
        let y0 = max(0, Int(rect.minY.rounded(.down)))
        let x1 = min(rep.pixelsWide, Int(rect.maxX.rounded(.up)))
        let y1 = min(rep.pixelsHigh, Int(rect.maxY.rounded(.up)))
        guard x1 > x0, y1 > y0 else { return 0 }
        let step = max(1, min(x1 - x0, y1 - y0) / 16)
        var count = 0
        for y in stride(from: y0, to: y1, by: step) {
            for x in stride(from: x0, to: x1, by: step) {
                let o = y * bpr + x * spp
                let r = bytes[o]
                let g = bytes[o + 1]
                let b = bytes[o + 2]
                // Near-white threshold mirrors sampleNonBlankPixels (~0.92).
                if r < 235 || g < 235 || b < 235 {
                    count += 1
                }
            }
        }
        return count
    }

    func testDefaultProductionSocketConstant() {
        XCTAssertEqual(BossEnginePaths.defaultProductionSocket, "/tmp/boss-engine.sock")
    }

    func testCaptureSuiteName() {
        XCTAssertEqual(BossDefaults.captureSuiteName, "dev.spinyfin.bossmacapp.capture")
    }

    func testPickWindowPrefersAgentCaptureTitleOverLargerAuxiliaryScenes() {
        let windows: [BossWindowCapture.WindowCandidate] = [
            .init(title: "UI Stalls", area: 900 * 700, isTitled: true, hasContentView: true),
            .init(
                title: "AGENT CAPTURE — isolated instance",
                area: 400 * 300,
                isTitled: true,
                hasContentView: true
            ),
            .init(title: "Metrics", area: 1_200 * 800, isTitled: true, hasContentView: true),
        ]
        XCTAssertEqual(BossWindowCapture.pickWindowIndex(from: windows), 1)
    }

    func testPickWindowFallsBackToLargestTitledWindow() {
        let windows: [BossWindowCapture.WindowCandidate] = [
            .init(title: "UI Stalls", area: 400 * 300, isTitled: true, hasContentView: true),
            .init(title: "Boss", area: 1_200 * 800, isTitled: true, hasContentView: true),
            .init(title: "untitled", area: 2_000 * 1_000, isTitled: false, hasContentView: true),
        ]
        XCTAssertEqual(BossWindowCapture.pickWindowIndex(from: windows), 1)
    }

    func testPickWindowReturnsNilWhenNothingHasContent() {
        let windows: [BossWindowCapture.WindowCandidate] = [
            .init(title: "empty", area: 100, isTitled: true, hasContentView: false),
        ]
        XCTAssertNil(BossWindowCapture.pickWindowIndex(from: windows))
    }

    @MainActor
    func testCoordinatorChatConversationFixtureIncludesLoginRequiredNotice() {
        let kinds: [CoordinatorChatNoticeKind] = BossCoordinatorChatCapture.fixtureItems().compactMap { item in
            if case .notice(let notice) = item.kind { return notice.noticeKind }
            return nil
        }
        XCTAssertTrue(kinds.contains(.sessionStarted))
        XCTAssertTrue(kinds.contains(.info))
        XCTAssertTrue(kinds.contains(.compaction))
        XCTAssertTrue(kinds.contains(.error))
        XCTAssertTrue(
            kinds.contains(.loginRequired),
            "conversation capture must render the login-required callout, not only list it in the doc comment"
        )
    }
}

/// Opaque fill view used only by the cacheDisplay hermetic pin.
private final class SolidFillView: NSView {
    var fillColor: NSColor = .systemBlue

    override var isOpaque: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        fillColor.setFill()
        bounds.fill()
    }
}
final class EngineProcessControllerTests: XCTestCase {
    func testReachableSocketRunsVersionCheckWhenPIDFileIsMissing() throws {
        let fixture = try Fixture(reachableSocket: .primary)
        let controller = fixture.makeController()
        defer { controller.stop() }

        try controller.start()

        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
        XCTAssertFalse(FileManager.default.fileExists(atPath: fixture.paths.pidPath))
    }

    func testLegacySocketRunsVersionCheckWhenStateRootSocketIsMissing() throws {
        let fixture = try Fixture(reachableSocket: .legacy)
        let controller = fixture.makeController()
        defer { controller.stop() }

        try controller.start()

        XCTAssertEqual(fixture.socketControl.fingerprintRequests, [fixture.paths.legacySocketPath!])
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
        XCTAssertFalse(FileManager.default.fileExists(atPath: fixture.paths.pidPath))
        XCTAssertFalse(FileManager.default.fileExists(atPath: fixture.paths.legacyPIDPath!))
    }

    func testStaleLegacyEngineIsStoppedBeforeReplacementUsesStateRootSocket() throws {
        let fixture = try Fixture(reachableSocket: .legacy, runningFingerprint: "stale-engine")
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        try controller.start()

        XCTAssertEqual(fixture.socketControl.shutdownRequests, [fixture.paths.legacySocketPath!])
        XCTAssertEqual(launchRecorder.socketPaths, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.processObserver.signals.isEmpty)
    }

    func testStopWaitsForPidExitBeforeLaunchingReplacement() throws {
        let fixture = try Fixture(reachableSocket: .primary, runningFingerprint: "stale-engine")
        fixture.processObserver.markRunning(fixture.runningPid)
        fixture.processObserver.liveChecksBeforeDeath = 3
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController(
            stopPolicy: Fixture.fastStopPolicy
        ) { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        try controller.start()

        XCTAssertEqual(fixture.socketControl.shutdownRequests, [fixture.paths.socketPath])
        XCTAssertEqual(launchRecorder.socketPaths, [fixture.paths.socketPath])
        XCTAssertTrue(fixture.processObserver.signals.isEmpty)
    }

    func testStopEscalatesSIGTERMThenSIGKILLWhenPidSurvivesSocketClose() throws {
        let fixture = try Fixture(reachableSocket: .primary, runningFingerprint: "stale-engine")
        fixture.processObserver.markRunning(fixture.runningPid)
        fixture.processObserver.dieOnSignal = SIGKILL
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController(
            stopPolicy: Fixture.fastStopPolicy
        ) { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        try controller.start()

        XCTAssertEqual(fixture.processObserver.signals, [
            SignalRecord(pid: fixture.runningPid, signal: SIGTERM),
            SignalRecord(pid: fixture.runningPid, signal: SIGKILL),
        ])
        XCTAssertEqual(launchRecorder.socketPaths, [fixture.paths.socketPath])
    }

    func testStopRefusesToLaunchWhenPidIsUnknown() throws {
        let fixture = try Fixture(
            reachableSocket: .primary,
            runningFingerprint: "stale-engine",
            announcePid: false
        )
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        XCTAssertThrowsError(try controller.start()) { error in
            XCTAssertTrue(
                error.localizedDescription.contains("no pid is available"),
                "unexpected error: \(error.localizedDescription)"
            )
        }
        XCTAssertTrue(launchRecorder.socketPaths.isEmpty)
    }

    func testStopRefusesToLaunchWhenPidSurvivesSIGKILL() throws {
        let fixture = try Fixture(reachableSocket: .primary, runningFingerprint: "stale-engine")
        fixture.processObserver.markRunning(fixture.runningPid)
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController(
            stopPolicy: Fixture.fastStopPolicy
        ) { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        XCTAssertThrowsError(try controller.start()) { error in
            XCTAssertTrue(
                error.localizedDescription.contains("still alive after SIGKILL"),
                "unexpected error: \(error.localizedDescription)"
            )
        }
        XCTAssertEqual(fixture.processObserver.signals, [
            SignalRecord(pid: fixture.runningPid, signal: SIGTERM),
            SignalRecord(pid: fixture.runningPid, signal: SIGKILL),
        ])
        XCTAssertTrue(launchRecorder.socketPaths.isEmpty)
    }

    func testClosedSocketWithLivePidFileNeverLaunchesWhileAlive() throws {
        let fixture = try Fixture(reachableSocket: .none)
        try "\(fixture.runningPid)\n".write(toFile: fixture.paths.pidPath, atomically: true, encoding: .utf8)
        fixture.processObserver.markRunning(fixture.runningPid)
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController(
            stopPolicy: Fixture.fastStopPolicy
        ) { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        XCTAssertThrowsError(try controller.start()) { error in
            XCTAssertTrue(
                error.localizedDescription.contains("still alive after SIGKILL"),
                "unexpected error: \(error.localizedDescription)"
            )
        }
        XCTAssertEqual(fixture.processObserver.signals, [
            SignalRecord(pid: fixture.runningPid, signal: SIGTERM),
            SignalRecord(pid: fixture.runningPid, signal: SIGKILL),
        ])
        XCTAssertTrue(launchRecorder.socketPaths.isEmpty)
    }

    func testClosedSocketWithLivePidFileLaunchesOnceEngineIsKilled() throws {
        let fixture = try Fixture(reachableSocket: .none)
        try "\(fixture.runningPid)\n".write(toFile: fixture.paths.pidPath, atomically: true, encoding: .utf8)
        fixture.processObserver.markRunning(fixture.runningPid)
        fixture.processObserver.dieOnSignal = SIGKILL
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController(
            stopPolicy: Fixture.fastStopPolicy
        ) { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        try controller.restart()

        XCTAssertEqual(launchRecorder.socketPaths, [fixture.paths.socketPath])
        XCTAssertFalse(FileManager.default.fileExists(atPath: fixture.paths.pidPath))
    }

    func testRetryAfterFailedStopDoesNotLaunchWhilePidAlive() throws {
        let fixture = try Fixture(reachableSocket: .none)
        try "\(fixture.runningPid)\n".write(toFile: fixture.paths.pidPath, atomically: true, encoding: .utf8)
        fixture.processObserver.markRunning(fixture.runningPid)
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController(
            stopPolicy: Fixture.fastStopPolicy
        ) { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        XCTAssertThrowsError(try controller.restart())
        XCTAssertThrowsError(try controller.restart())
        XCTAssertTrue(launchRecorder.socketPaths.isEmpty)
    }

    func testUnresponsiveReachableEngineIsKeptWithoutReplacement() throws {
        let fixture = try Fixture(reachableSocket: .primary, fingerprintAvailable: false)
        let launchRecorder = LaunchRecorder()
        let controller = fixture.makeController { _, _, socketPath in
            launchRecorder.record(socketPath)
            return 4242
        }
        defer { controller.stop() }

        try controller.start()

        XCTAssertEqual(fixture.socketControl.fingerprintRequests, Array(repeating: fixture.paths.socketPath, count: 3))
        XCTAssertTrue(fixture.socketControl.shutdownRequests.isEmpty)
        XCTAssertTrue(launchRecorder.socketPaths.isEmpty)
    }

    func testFailedEngineStartPropagatesTheLaunchErrorToTheBannerState() throws {
        let fixture = try Fixture(reachableSocket: .none)
        let controller = fixture.makeController { _, _, _ in
            throw NSError(
                domain: "EngineFixture",
                code: 23,
                userInfo: [NSLocalizedDescriptionKey: "refusing-to-start-events-socket-owned"]
            )
        }
        defer { controller.stop() }
        let surfaced = expectation(description: "launch error surfaced")
        controller.onSupervisionStateChange = { state in
            if state == .restartFailed(attempt: nil, message: "refusing-to-start-events-socket-owned") {
                surfaced.fulfill()
            }
        }

        XCTAssertThrowsError(try controller.start()) { error in
            XCTAssertEqual(error.localizedDescription, "refusing-to-start-events-socket-owned")
        }
        wait(for: [surfaced], timeout: 1)
    }

    func testConnectedEngineAlwaysClearsUnreachableBanner() {
        XCTAssertFalse(
            shouldShowEngineUnreachableBanner(
                isConnected: true,
                showConnectionLostBanner: true,
                supervisionState: .gaveUp(attempts: 6, lastError: "refused to start")
            )
        )
    }

    func testFailedRestartHasAnUnreachableBannerSurface() {
        XCTAssertTrue(
            shouldShowEngineUnreachableBanner(
                isConnected: false,
                showConnectionLostBanner: false,
                supervisionState: .restartFailed(attempt: 2, message: "refused to start")
            )
        )
    }

    func testUpgradeHoldsLockedHandoffMarkerAcrossShutdownAndLaunchAndCleansUp() throws {
        let fixture = try Fixture(reachableSocket: .primary, runningFingerprint: "stale-engine")
        let observedDuringShutdown = LockBox<EngineHandoffPayload?>(nil)
        let lockedDuringShutdown = LockBox<Bool>(false)
        let observedDuringLaunch = LockBox<String?>(nil)
        fixture.socketControl.onShutdown = {
            let markerPath = fixture.paths.handoffMarkerPath
            if let data = try? Data(contentsOf: URL(fileURLWithPath: markerPath)) {
                observedDuringShutdown.set(try? JSONDecoder().decode(EngineHandoffPayload.self, from: data))
            }
            let probeFD = Darwin.open(markerPath, O_RDONLY | O_CLOEXEC)
            if probeFD >= 0 {
                defer { _ = Darwin.close(probeFD) }
                if flock(probeFD, LOCK_SH | LOCK_NB) != 0 && errno == EWOULDBLOCK {
                    lockedDuringShutdown.set(true)
                } else {
                    _ = flock(probeFD, LOCK_UN)
                }
            }
        }

        let controllerBox = LockBox<EngineProcessController?>(nil)
        let controller = fixture.makeController { _, _, _ in
            observedDuringLaunch.set(controllerBox.get()?.activeHandoffToken)
            XCTAssertTrue(FileManager.default.fileExists(atPath: fixture.paths.handoffMarkerPath))
            return 4242
        }
        controllerBox.set(controller)
        defer {
            controller.stop()
            controllerBox.set(nil)
        }

        try controller.start()

        let payload = try XCTUnwrap(
            observedDuringShutdown.get(),
            "handoff marker must be published before sending Shutdown RPC"
        )
        XCTAssertTrue(lockedDuringShutdown.get(), "handoff marker must hold LOCK_EX during Shutdown RPC")
        XCTAssertEqual(payload.appPID, UInt32(getpid()))
        XCTAssertEqual(payload.replacingPID, UInt32(fixture.runningPid))
        XCTAssertEqual(payload.socketPath, fixture.paths.socketPath)
        XCTAssertFalse(payload.handoffToken.isEmpty)
        XCTAssertEqual(observedDuringLaunch.get(), payload.handoffToken)
        XCTAssertNil(controller.activeHandoffToken)
        XCTAssertFalse(
            FileManager.default.fileExists(atPath: fixture.paths.handoffMarkerPath),
            "handoff marker must be removed once replacement launch completes"
        )
    }

    func testMatchingVersionCheckDoesNotPublishHandoffMarker() throws {
        let fixture = try Fixture(reachableSocket: .primary)
        let controller = fixture.makeController()
        defer { controller.stop() }

        try controller.start()

        XCTAssertFalse(FileManager.default.fileExists(atPath: fixture.paths.handoffMarkerPath))
    }

    func testKillSwitchInFeatureFlagsTomlSuppressesHandoffMarker() throws {
        let fixture = try Fixture(reachableSocket: .primary, runningFingerprint: "stale-engine")
        try "engine_upgrade_handoff_gate = false\n".write(
            toFile: fixture.paths.featureFlagsPath,
            atomically: true,
            encoding: .utf8
        )
        let markerSeenOnShutdown = LockBox<Bool>(false)
        let markerSeenOnLaunch = LockBox<Bool>(false)
        fixture.socketControl.onShutdown = {
            markerSeenOnShutdown.set(FileManager.default.fileExists(atPath: fixture.paths.handoffMarkerPath))
        }
        let controller = fixture.makeController { _, _, _ in
            markerSeenOnLaunch.set(FileManager.default.fileExists(atPath: fixture.paths.handoffMarkerPath))
            return 4242
        }
        defer { controller.stop() }

        try controller.start()

        XCTAssertFalse(markerSeenOnShutdown.get())
        XCTAssertFalse(markerSeenOnLaunch.get())
    }

    func testHandoffPublicationFailureAbortsUpgradeAndRestartBeforeShutdown() throws {
        // Blocking `<pidPath>.handoff` with a directory forces `rename` to fail with EISDIR.
        let upgradeFixture = try Fixture(reachableSocket: .primary, runningFingerprint: "stale-engine")
        try FileManager.default.createDirectory(
            atPath: upgradeFixture.paths.handoffMarkerPath,
            withIntermediateDirectories: true
        )
        let upgradeLaunches = LaunchRecorder()
        let upgradeController = upgradeFixture.makeController { _, _, socketPath in
            upgradeLaunches.record(socketPath)
            return 4242
        }
        defer { upgradeController.stop() }

        XCTAssertThrowsError(try upgradeController.start())
        XCTAssertTrue(
            upgradeFixture.socketControl.shutdownRequests.isEmpty,
            "upgrade must not send Shutdown RPC when handoff marker publication fails"
        )
        XCTAssertTrue(
            upgradeLaunches.socketPaths.isEmpty,
            "upgrade must not launch a replacement when handoff marker publication fails"
        )
        XCTAssertNotNil(
            upgradeController.lastLaunchError,
            "handoff publication failure must surface through the non-modal launch-error path"
        )

        let restartFixture = try Fixture(reachableSocket: .primary)
        try FileManager.default.createDirectory(
            atPath: restartFixture.paths.handoffMarkerPath,
            withIntermediateDirectories: true
        )
        let restartLaunches = LaunchRecorder()
        let restartController = restartFixture.makeController { _, _, socketPath in
            restartLaunches.record(socketPath)
            return 4242
        }
        defer { restartController.stop() }

        XCTAssertThrowsError(try restartController.restart())
        XCTAssertTrue(
            restartFixture.socketControl.shutdownRequests.isEmpty,
            "restart must not send Shutdown RPC when handoff marker publication fails"
        )
        XCTAssertTrue(
            restartLaunches.socketPaths.isEmpty,
            "restart must not launch a replacement when handoff marker publication fails"
        )
        XCTAssertNotNil(
            restartController.lastLaunchError,
            "restart handoff publication failure must surface through lastLaunchError"
        )
    }

    func testForceRestartUnderBazelRunUsesBazelRunHandoffTTL() throws {
        // Under XCTest, Bundle.main has no bundled engine binary, so
        // resolveEngineCommand falls back to `bazel run //tools/boss/engine/core:engine`.
        let fixture = try Fixture(reachableSocket: .primary)
        let observedPayload = LockBox<EngineHandoffPayload?>(nil)
        let beforeMs = Int64((Date().timeIntervalSince1970 * 1000.0).rounded())
        fixture.socketControl.onShutdown = {
            if let data = FileManager.default.contents(atPath: fixture.paths.handoffMarkerPath),
               let payload = try? JSONDecoder().decode(EngineHandoffPayload.self, from: data)
            {
                observedPayload.set(payload)
            }
        }
        let controller = fixture.makeController(forceRestart: true) { _, _, _ in 4242 }
        defer { controller.stop() }

        try controller.start()

        let payload = try XCTUnwrap(
            observedPayload.get(),
            "forceRestart must publish a handoff marker before Shutdown RPC"
        )
        let ttlMs = payload.expiresAtEpochMs - beforeMs
        XCTAssertGreaterThan(
            ttlMs,
            Int64((EngineHandoffGuard.defaultTTL + 30) * 1000.0),
            "forceRestart under bazel run must use bazelRunTTL (150s), not defaultTTL (60s); got \(ttlMs)ms"
        )
    }
}

private extension EngineProcessControllerTests {
    enum ReachableSocket: Equatable {
        case primary
        case legacy
        case none
    }

    struct SignalRecord: Equatable {
        let pid: pid_t
        let signal: Int32
    }

    final class FakeSocketControl: EngineSocketControlling, @unchecked Sendable {
        private let lock = NSLock()
        private let reachableSocket: String
        private let expectedFingerprint: String?
        private let runningPid: pid_t?
        private var requests: [String] = []
        private var shutdowns: [String] = []
        var onShutdown: (@Sendable () -> Void)?

        init(reachableSocket: String, expectedFingerprint: String?, runningPid: pid_t?) {
            self.reachableSocket = reachableSocket
            self.expectedFingerprint = expectedFingerprint
            self.runningPid = runningPid
        }

        var fingerprintRequests: [String] {
            lock.withLock { requests }
        }

        var shutdownRequests: [String] {
            lock.withLock { shutdowns }
        }

        func isReachable(socketPath: String, timeoutSeconds _: Double) -> Bool {
            socketPath == reachableSocket
        }

        func peerPID(socketPath: String, timeoutSeconds _: Double) -> pid_t? {
            socketPath == reachableSocket ? runningPid : nil
        }

        func fingerprint(socketPath: String, timeoutSeconds _: Double) -> String? {
            lock.withLock { requests.append(socketPath) }
            return expectedFingerprint
        }

        func shutdown(socketPath: String, tokenPath _: String, timeoutSeconds _: Double) throws -> pid_t? {
            onShutdown?()
            lock.withLock { shutdowns.append(socketPath) }
            return runningPid
        }

        func waitForClose(socketPath _: String, timeoutSeconds _: Double) -> Bool {
            true
        }
    }

    final class FakeProcessObserver: EngineProcessObserving, @unchecked Sendable {
        private let lock = NSLock()
        private var alive: Set<pid_t> = []
        private var recordedSignals: [SignalRecord] = []
        /// After this many `isRunning` hits on a live pid, mark it dead.
        /// Simulates the process exiting during the pid-exit wait.
        var liveChecksBeforeDeath: Int?
        var dieOnSignal: Int32?
        private var liveChecks = 0

        var signals: [SignalRecord] {
            lock.withLock { recordedSignals }
        }

        func markRunning(_ pid: pid_t) {
            lock.withLock { _ = alive.insert(pid) }
        }

        func markDead(_ pid: pid_t) {
            lock.withLock { _ = alive.remove(pid) }
        }

        func isRunning(_ pid: pid_t) -> Bool {
            lock.withLock {
                guard alive.contains(pid) else { return false }
                if let remaining = liveChecksBeforeDeath {
                    liveChecks += 1
                    if liveChecks >= remaining {
                        alive.remove(pid)
                    }
                }
                return alive.contains(pid)
            }
        }

        func isLikelyEngine(_: pid_t) -> Bool {
            true
        }

        func sendSignal(_ pid: pid_t, _ signal: Int32) {
            lock.withLock {
                recordedSignals.append(SignalRecord(pid: pid, signal: signal))
                if dieOnSignal == signal {
                    alive.remove(pid)
                }
            }
        }
    }

    final class LaunchRecorder: @unchecked Sendable {
        private let lock = NSLock()
        private var recordedSocketPaths: [String] = []

        var socketPaths: [String] {
            lock.withLock { recordedSocketPaths }
        }

        func record(_ socketPath: String) {
            lock.withLock { recordedSocketPaths.append(socketPath) }
        }
    }

    final class LockBox<Value>: @unchecked Sendable {
        private let lock = NSLock()
        private var value: Value

        init(_ value: Value) {
            self.value = value
        }

        func set(_ newValue: Value) {
            lock.withLock { value = newValue }
        }

        func get() -> Value {
            lock.withLock { value }
        }
    }

    struct Fixture {
        static let runningPid: pid_t = 4321
        static let fastStopPolicy = EngineStopPolicy(
            socketCloseTimeout: 0.2,
            pidExitTimeout: 0.12,
            termWaitTimeout: 0.12,
            killWaitTimeout: 0.12,
            pollInterval: 0.02
        )

        let temp: URL
        let paths: BossEnginePaths
        let bundledEnginePath: String
        let socketControl: FakeSocketControl
        let processObserver: FakeProcessObserver
        let runningPid: pid_t

        init(
            reachableSocket: ReachableSocket,
            runningFingerprint: String? = nil,
            fingerprintAvailable: Bool = true,
            announcePid: Bool = true
        ) throws {
            let testRoot = ProcessInfo.processInfo.environment["TEST_TMPDIR"]
                .map { URL(fileURLWithPath: $0, isDirectory: true) }
                ?? FileManager.default.temporaryDirectory
            temp = testRoot
                .appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: temp, withIntermediateDirectories: true)
            let primarySocket = temp.appendingPathComponent("engine.sock").path
            let legacySocket = temp.appendingPathComponent("legacy.sock").path
            paths = BossEnginePaths(
                socketPath: primarySocket,
                pidPath: temp.appendingPathComponent("engine.pid").path,
                controlTokenPath: temp.appendingPathComponent("engine-control.token").path,
                legacySocketPath: legacySocket,
                legacyPIDPath: temp.appendingPathComponent("legacy.pid").path
            )
            bundledEnginePath = temp.appendingPathComponent("bundled-engine").path
            let contents = Data("bundled engine fixture".utf8)
            try contents.write(to: URL(fileURLWithPath: bundledEnginePath))
            let fingerprint = SHA256.hash(data: contents).prefix(6)
                .map { String(format: "%02x", $0) }
                .joined()
            let reachablePath: String
            switch reachableSocket {
            case .primary: reachablePath = primarySocket
            case .legacy: reachablePath = legacySocket
            case .none: reachablePath = temp.appendingPathComponent("unreachable.sock").path
            }
            runningPid = Self.runningPid
            socketControl = FakeSocketControl(
                reachableSocket: reachablePath,
                expectedFingerprint: fingerprintAvailable ? (runningFingerprint ?? fingerprint) : nil,
                runningPid: announcePid ? runningPid : nil
            )
            processObserver = FakeProcessObserver()
        }

        func makeController(
            forceRestart: Bool = false,
            stopPolicy: EngineStopPolicy = .default,
            // The production default (30s) is real wall time: a test with a
            // live PID and no socket would spend half its shard's budget
            // waiting for a fake engine that never binds.
            lockHolderStartupTimeout: TimeInterval = 0.05,
            launchHandler: (@Sendable (String, String?, String) throws -> pid_t)? = nil
        ) -> EngineProcessController {
            EngineProcessController(
                paths: paths,
                launchDirectory: temp.path,
                forceRestart: forceRestart,
                stopOnExit: false,
                restartPolicy: .default,
                socketControl: socketControl,
                processObserver: processObserver,
                stopPolicy: stopPolicy,
                bundledEnginePathOverride: bundledEnginePath,
                launchHandler: launchHandler,
                lockHolderStartupTimeout: lockHolderStartupTimeout
            )
        }
    }
}
