import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Renders `AutomationPauseToolbarButton` in both states and both
/// appearances via a detached `NSHostingView` (no `NSWindow` — that
/// path segfaults under the bazel XCTest host; see `BossCaptureTests`).
/// Used to produce glanceable evidence that paused is an orange filled
/// capsule and running is a quiet outline.
@MainActor
final class AutomationPauseToolbarRenderTests: XCTestCase {
    func testPausedAndRunningRendersDifferInBothAppearances() throws {
        let temporaryDirectory = URL(
            fileURLWithPath: ProcessInfo.processInfo.environment["TEST_TMPDIR"] ?? NSTemporaryDirectory(),
            isDirectory: true
        )
        let dest = temporaryDirectory
            .appendingPathComponent("boss-auto-toolbar-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dest, withIntermediateDirectories: true)
        addTeardownBlock {
            try? FileManager.default.removeItem(at: dest)
        }

        let combinations: [(paused: Bool, appearance: NSAppearance.Name, name: String)] = [
            (false, .aqua, "running-light.png"),
            (false, .darkAqua, "running-dark.png"),
            (true, .aqua, "paused-light.png"),
            (true, .darkAqua, "paused-dark.png"),
        ]

        var orangeFractions: [String: Double] = [:]
        for combo in combinations {
            let rep = try render(paused: combo.paused, appearance: combo.appearance)
            let url = dest.appendingPathComponent(combo.name)
            guard let data = rep.representation(using: .png, properties: [:]) else {
                XCTFail("PNG encode failed for \(combo.name)")
                return
            }
            try data.write(to: url)

            guard !isUniformlyBlank(rep) else {
                throw XCTSkip("render came back uniformly blank; host does not support offscreen SwiftUI rendering")
            }
            orangeFractions[combo.name] = orangeFraction(rep)
        }

        // Write an index of the four PNG paths so they can be collected as review evidence.
        let index = dest.appendingPathComponent("paths.txt")
        try combinations.map { dest.appendingPathComponent($0.name).path }
            .joined(separator: "\n")
            .write(to: index, atomically: true, encoding: .utf8)
        print("AUTOMATION_PAUSE_TOOLBAR_FIXTURES=\(dest.path)")

        // Paused renders a filled orange capsule across a substantial share of the frame;
        // running is a quiet outline with essentially none.
        let minPausedOrangeFraction = 0.05
        let maxRunningOrangeFraction = 0.01
        XCTAssertGreaterThan(orangeFractions["paused-light.png"] ?? 0, minPausedOrangeFraction)
        XCTAssertGreaterThan(orangeFractions["paused-dark.png"] ?? 0, minPausedOrangeFraction)
        XCTAssertLessThan(orangeFractions["running-light.png"] ?? 1, maxRunningOrangeFraction)
        XCTAssertLessThan(orangeFractions["running-dark.png"] ?? 1, maxRunningOrangeFraction)
    }

    func testToolbarControlsMatchRegularSegmentedControlMinHeight() {
        let segmented = NSSegmentedControl(labels: ["Board", "Table"], trackingMode: .selectOne, target: nil, action: nil)
        segmented.controlSize = .regular
        let segmentedHeight = segmented.fittingSize.height
        XCTAssertEqual(
            ToolbarControlMetrics.minControlHeight,
            segmentedHeight,
            accuracy: 2.0,
            "ToolbarControlMetrics.minControlHeight should match regular NSSegmentedControl height (\(segmentedHeight)pt)"
        )

        let pausedModel = makeModel(paused: true)
        let runningModel = makeModel(paused: false)
        let unbadgedBellModel = makeNotificationModel(openCount: 0)
        let badgedBellModel = makeNotificationModel(openCount: 3)
        let cappedBellModel = makeNotificationModel(openCount: 100)
        let bgWorkModel = makeBackgroundWorkModel(count: 100)
        let gkHealthyModel = makeGatekeeperModel(eventCount: 3, isUnhealthy: false)
        let gkCappedModel = makeGatekeeperModel(eventCount: 100, isUnhealthy: false)
        let gkUnhealthyModel = makeGatekeeperModel(eventCount: 0, isUnhealthy: true)

        let views: [(String, AnyView)] = [
            ("pause-paused", AnyView(AutomationPauseToolbarButton(model: pausedModel))),
            ("pause-running", AnyView(AutomationPauseToolbarButton(model: runningModel))),
            ("bell-unbadged", AnyView(NotificationsToolbarButton(model: unbadgedBellModel))),
            ("bell-3", AnyView(NotificationsToolbarButton(model: badgedBellModel))),
            ("bell-99+", AnyView(NotificationsToolbarButton(model: cappedBellModel))),
            ("bgwork-99+", AnyView(BackgroundWorkToolbarButton(model: bgWorkModel))),
            ("gatekeeper-3", AnyView(GatekeeperDigestTitlebarButton(model: gkHealthyModel, now: Self.referenceNow))),
            ("gatekeeper-100", AnyView(GatekeeperDigestTitlebarButton(model: gkCappedModel, now: Self.referenceNow))),
            ("gatekeeper-unhealthy", AnyView(GatekeeperDigestTitlebarButton(model: gkUnhealthyModel, now: Self.referenceNow))),
        ]

        var widths: [String: CGFloat] = [:]
        for (name, view) in views {
            let host = NSHostingView(rootView: view)
            let size = host.fittingSize
            widths[name] = size.width
            XCTAssertGreaterThanOrEqual(
                size.height,
                ToolbarControlMetrics.minControlHeight,
                "\(name) height \(size.height) must be >= \(ToolbarControlMetrics.minControlHeight)"
            )
        }

        XCTAssertGreaterThan(
            widths["bell-3"] ?? 0,
            widths["bell-unbadged"] ?? .greatestFiniteMagnitude,
            "badged bell must reserve extra trailing width compared to unbadged bell"
        )
        XCTAssertGreaterThan(
            widths["bell-99+"] ?? 0,
            widths["bell-3"] ?? .greatestFiniteMagnitude,
            "99+ bell must reserve extra trailing width compared to 1-digit badge"
        )
    }

    func testBadgedToolbarButtonsKeepBadgeInsideLabelBoundsAndGlyphVisible() throws {
        let margin: CGFloat = 16
        let unbadgedBell = NotificationsToolbarButton(model: makeNotificationModel(openCount: 0))
        let badgedBell3 = NotificationsToolbarButton(model: makeNotificationModel(openCount: 3))
        let badgedBell99 = NotificationsToolbarButton(model: makeNotificationModel(openCount: 100))
        let bgWork1 = BackgroundWorkToolbarButton(model: makeBackgroundWorkModel(count: 1))
        let bgWork99 = BackgroundWorkToolbarButton(model: makeBackgroundWorkModel(count: 100))
        let gk3 = GatekeeperDigestTitlebarButton(model: makeGatekeeperModel(eventCount: 3, isUnhealthy: false), now: Self.referenceNow)
        let gk99 = GatekeeperDigestTitlebarButton(model: makeGatekeeperModel(eventCount: 100, isUnhealthy: false), now: Self.referenceNow)
        let gkUnhealthy = GatekeeperDigestTitlebarButton(model: makeGatekeeperModel(eventCount: 0, isUnhealthy: true), now: Self.referenceNow)

        let cases: [(name: String, view: AnyView, expectBadge: Bool, badgeColor: BadgeColorFamily, checkLeadingGlyph: Bool)] = [
            ("notifications-unbadged", AnyView(unbadgedBell), false, .red, false),
            ("notifications-3", AnyView(badgedBell3), true, .red, true),
            ("notifications-99+", AnyView(badgedBell99), true, .red, true),
            ("bgwork-1", AnyView(bgWork1), true, .anyAccent, true),
            ("bgwork-99+", AnyView(bgWork99), true, .anyAccent, true),
            ("gatekeeper-3", AnyView(gk3), true, .anyAccent, true),
            ("gatekeeper-100", AnyView(gk99), true, .anyAccent, true),
            // Unhealthy-at-zero has no numeric badge; the orange shield must not
            // be treated as one. Bounds and glyph visibility still apply.
            ("gatekeeper-unhealthy", AnyView(gkUnhealthy), false, .red, true),
        ]

        for testCase in cases {
            let measureHost = NSHostingView(rootView: testCase.view)
            let fitting = measureHost.fittingSize
            XCTAssertGreaterThan(fitting.width, 0, "\(testCase.name) fitting width")
            XCTAssertGreaterThanOrEqual(fitting.height, ToolbarControlMetrics.minControlHeight, "\(testCase.name) fitting height")

            let canvasWidth = ceil(fitting.width) + margin * 2
            let canvasHeight = ceil(fitting.height) + margin * 2
            let paddedRoot = testCase.view
                .frame(width: fitting.width, height: fitting.height)
                .padding(margin)
                .frame(width: canvasWidth, height: canvasHeight)
                .background(Color.white)

            let host = NSHostingView(rootView: paddedRoot)
            host.appearance = NSAppearance(named: .aqua)
            host.frame = NSRect(x: 0, y: 0, width: canvasWidth, height: canvasHeight)
            host.layoutSubtreeIfNeeded()

            guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else {
                throw XCTSkip("bitmapImageRepForCachingDisplay returned nil for \(testCase.name)")
            }
            host.cacheDisplay(in: host.bounds, to: rep)
            guard !isUniformlyBlank(rep) else {
                throw XCTSkip("render came back uniformly blank for \(testCase.name)")
            }

            let scaleX = CGFloat(rep.pixelsWide) / canvasWidth
            let scaleY = CGFloat(rep.pixelsHigh) / canvasHeight
            // Label rect in bitmap pixel coordinates (with a 2px AA tolerance).
            let labelMinX = Int(floor((margin - 2) * scaleX))
            let labelMaxX = Int(ceil((margin + fitting.width + 2) * scaleX))
            let labelMinY = Int(floor((margin - 2) * scaleY))
            let labelMaxY = Int(ceil((margin + fitting.height + 2) * scaleY))

            var badgeInside = 0
            var badgeOutside = 0
            var nonWhiteOutside = 0
            var leadingNonWhiteInside = 0
            // Leading 40% of the label width where the glyph (bell/gear/shield) lives.
            let leadingMaxX = Int(floor((margin + fitting.width * 0.42) * scaleX))

            guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else {
                XCTFail("missing bitmapData for \(testCase.name)")
                return
            }

            for y in 0..<rep.pixelsHigh {
                for x in 0..<rep.pixelsWide {
                    let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                    let r = bytes[offset]
                    let g = bytes[offset + 1]
                    let b = bytes[offset + 2]
                    let isNonWhite = r < 240 || g < 240 || b < 240
                    let isBadge = matchesBadgeColor(testCase.badgeColor, r: r, g: g, b: b)
                    let insideLabel = x >= labelMinX && x < labelMaxX && y >= labelMinY && y < labelMaxY

                    if insideLabel {
                        if isBadge { badgeInside += 1 }
                        if isNonWhite && x < leadingMaxX { leadingNonWhiteInside += 1 }
                    } else {
                        if isBadge { badgeOutside += 1 }
                        if isNonWhite { nonWhiteOutside += 1 }
                    }
                }
            }

            XCTAssertEqual(
                badgeOutside,
                0,
                "\(testCase.name): badge pixels must not overflow outside the button's rendered label bounds"
            )
            XCTAssertEqual(
                nonWhiteOutside,
                0,
                "\(testCase.name): rendered pixels must stay inside the button's label bounds"
            )
            if testCase.expectBadge {
                XCTAssertGreaterThan(
                    badgeInside,
                    0,
                    "\(testCase.name): expected badge pixels inside the button's label bounds"
                )
            } else {
                XCTAssertEqual(
                    badgeInside,
                    0,
                    "\(testCase.name): unbadged button must not render badge pixels"
                )
            }
            if testCase.checkLeadingGlyph {
                XCTAssertGreaterThan(
                    leadingNonWhiteInside,
                    0,
                    "\(testCase.name): glyph must remain visible in the leading portion of the label bounds"
                )
            }
        }
    }

    private enum BadgeColorFamily {
        case red
        case anyAccent
    }

    private func matchesBadgeColor(_ family: BadgeColorFamily, r: UInt8, g: UInt8, b: UInt8) -> Bool {
        switch family {
        case .red:
            return r > 180 && g < 110 && b < 110
        case .anyAccent:
            // AccentColor (typically blue on macOS) or any strongly chromatic pill pixel.
            let maxC = max(r, max(g, b))
            let minC = min(r, min(g, b))
            return Int(maxC) - Int(minC) > 60
        }
    }

    private static let referenceNow = Date(timeIntervalSince1970: 1_796_400_000)

    private func makeModel(paused: Bool) -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        if paused {
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [
                    EngineHealthIssue(
                        kind: EngineHealthIssue.automationPausedKind,
                        severity: "warning",
                        title: "Automations paused",
                        body: "…"
                    ),
                ]
            ))
        }
        model.isConnected = true
        return model
    }

    private func makeNotificationModel(openCount: Int) -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-notif-\(UUID().uuidString).sock")
        model.selectedWorkProductID = "prod_1"
        model.attentionGroupsByProductID["prod_1"] = (0..<openCount).map { idx in
            AttentionGroup(
                id: "ag_\(idx)",
                productID: "prod_1",
                shortID: idx + 1,
                kind: "question",
                associationProjectID: "proj_1",
                associationTaskID: nil,
                sourceKind: "manual",
                sourceTaskID: nil,
                sourceRunID: nil,
                sourceDocPath: nil,
                sourceDocRepoRemoteURL: nil,
                sourceDocBranch: nil,
                groupingKey: "key_\(idx)",
                generation: 1,
                state: "open",
                producedArtifactKind: nil,
                producedArtifactRef: nil,
                createdAt: "1796400000",
                actionedAt: nil,
                dismissedAt: nil
            )
        }
        model.refreshSelectedProductAttentionCaches()
        return model
    }

    private func makeBackgroundWorkModel(count: Int) -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-bg-\(UUID().uuidString).sock")
        model.backgroundWork = (0..<count).map { idx in
            BackgroundWorkItem(
                id: "bg_\(idx)",
                kind: .projectPlanner,
                phase: "Planning",
                productID: "prod_1",
                sourceID: "src_\(idx)",
                title: "Planner",
                projectID: "proj_1",
                startedAt: "1796400000",
                workItemID: nil
            )
        }
        return model
    }

    private func makeGatekeeperModel(eventCount: Int, isUnhealthy: Bool) -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-gk-\(UUID().uuidString).sock")
        if isUnhealthy {
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [
                    EngineHealthIssue(
                        kind: ChatViewModel.bgCoordinatorUnhealthyHealthKind,
                        severity: "warning",
                        title: "Background coordinator unavailable",
                        body: "…"
                    ),
                ]
            ))
        }
        if eventCount > 0 {
            let nowEpoch = Int(Self.referenceNow.timeIntervalSince1970)
            let details: [GatekeeperEventDetail] = (0..<eventCount).map { idx in
                GatekeeperEventDetail(
                    event: GatekeeperEvent(
                        id: "gk_\(idx)",
                        workItemID: "task_1",
                        productID: "prod_1",
                        executionID: "exec_gk_\(idx)",
                        createdAt: String(nowEpoch - 60 - idx),
                        originalPayloadJSON: #"{"reason":"test"}"#,
                        state: .resolved,
                        taskDescriptionSHA256: "sha",
                        taskSnapshotUpdatedAt: String(nowEpoch - 70 - idx),
                        triggerKind: .operatorQuestion,
                        decisionSummary: "Answered",
                        disposition: .answered,
                        operatorQuestionID: nil,
                        proposalID: nil,
                        resolvedAt: String(nowEpoch - 30 - idx),
                        resultQuestionID: nil,
                        startedAt: String(nowEpoch - 55 - idx),
                        statusLabel: nil
                    ),
                    actions: []
                )
            }
            model.gatekeeperDigest = GatekeeperDigest(
                events: details,
                notes: "",
                ownerPendingCount: eventCount
            )
        }
        return model
    }

    private func render(paused: Bool, appearance: NSAppearance.Name) throws -> NSBitmapImageRep {
        let model = ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
        if paused {
            model.applyEventForTest(.engineHealthResult(
                apiKeyPresent: true,
                issues: [
                    EngineHealthIssue(
                        kind: EngineHealthIssue.automationPausedKind,
                        severity: "warning",
                        title: "Automations paused",
                        body: "…"
                    ),
                ]
            ))
        }
        model.isConnected = true

        let root = AutomationPauseToolbarButton(model: model)
            .padding(12)
            .background(Color(nsColor: .windowBackgroundColor))
            .frame(width: 160, height: 44)
        let host = NSHostingView(rootView: root)
        host.appearance = NSAppearance(named: appearance)
        host.frame = NSRect(x: 0, y: 0, width: 160, height: 44)
        host.layoutSubtreeIfNeeded()

        let bounds = host.bounds
        guard let rep = host.bitmapImageRepForCachingDisplay(in: bounds) else {
            throw XCTSkip("bitmapImageRepForCachingDisplay returned nil")
        }
        host.cacheDisplay(in: bounds, to: rep)
        return rep
    }

    /// True when every sampled pixel is identical, i.e. the host did not
    /// actually render the capsule (blank canvas rather than a real signal).
    private func isUniformlyBlank(_ rep: NSBitmapImageRep) -> Bool {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return true }
        var first: [UInt8]?
        for y in stride(from: 0, to: rep.pixelsHigh, by: 4) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 4) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let pixel = [bytes[offset], bytes[offset + 1], bytes[offset + 2]]
                if let seen = first {
                    if pixel != seen { return false }
                } else {
                    first = pixel
                }
            }
        }
        return true
    }

    /// Fraction of sampled pixels whose color falls within the systemOrange
    /// family (`Color.orange` fill used by the paused capsule), tolerant of
    /// antialiasing and appearance-driven blending.
    private func orangeFraction(_ rep: NSBitmapImageRep) -> Double {
        guard let bytes = rep.bitmapData, rep.samplesPerPixel >= 3 else { return 0 }
        var orangeCount = 0
        var sampleCount = 0
        for y in stride(from: 0, to: rep.pixelsHigh, by: 2) {
            for x in stride(from: 0, to: rep.pixelsWide, by: 2) {
                let offset = y * rep.bytesPerRow + x * rep.samplesPerPixel
                let red = bytes[offset]
                let green = bytes[offset + 1]
                let blue = bytes[offset + 2]
                sampleCount += 1
                if red > 200, green > 90, green < 210, blue < 100 {
                    orangeCount += 1
                }
            }
        }
        guard sampleCount > 0 else { return 0 }
        return Double(orangeCount) / Double(sampleCount)
    }
}
