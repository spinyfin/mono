import AppKit
import SwiftUI
import XCTest
@testable import Boss

final class DriverTrafficLevelsTests: XCTestCase {
    func testDecodesAdditiveLevelsStatusAndOmitsItWhenAbsent() {
        XCTAssertEqual(
            DriverTrafficLevelsStatus.decode(from: [
                "type": "driver_traffic_split_result",
                "split": ["grok": 10, "claude": 20, "codex": 30, "agy": 40],
            ]),
            .empty
        )
        let status = DriverTrafficLevelsStatus.decode(from: [
            "custom": NSNumber(value: true),
            "last_on": "grok",
            "preview": NSNumber(value: false),
            "levels": [
                "claude": "off", "codex": "a_little", "grok": "a_lot",
                "agy": "normal", "agy-3p": "normal", "kiro": "off", "bedrock": "a_little",
            ],
        ])
        XCTAssertTrue(status.custom)
        XCTAssertEqual(status.lastOn, "grok")
        XCTAssertFalse(status.preview)
        XCTAssertEqual(status.levels?.grok, .aLot)
        XCTAssertEqual(status.levels?.agy3p, .normal)
        XCTAssertEqual(status.levels?.bedrock, .aLittle)
    }

    @MainActor
    func testPreviewOverlayDoesNotReplaceConfirmedSplit() {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-levels-\(UUID().uuidString).sock")
        let confirmed = DriverTrafficSplit(grok: 60, claude: 0, codex: 5, agy: 15, agy3p: 15, kiro: 0, bedrock: 5)
        let confirmedLevels = DriverTrafficLevels(
            claude: .off, codex: .aLittle, grok: .aLot, agy: .normal,
            agy3p: .normal, kiro: .off, bedrock: .aLittle
        )
        model.applyEventForTest(.driverTrafficSplitResult(
            split: confirmed,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: confirmedLevels, preview: false)
        ))
        XCTAssertEqual(model.driverTrafficSplit, confirmed)
        XCTAssertEqual(model.displayedDriverTrafficSplit, confirmed)
        XCTAssertTrue(model.isDriverTrafficLevelsEnabled)

        model.driverTrafficPreviewHover = (.grok, .normal)
        let preview = DriverTrafficSplit(grok: 28, claude: 0, codex: 9, agy: 27, agy3p: 27, kiro: 0, bedrock: 9)
        model.applyEventForTest(.driverTrafficSplitResult(
            split: preview,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(
                custom: false, lastOn: nil,
                levels: DriverTrafficLevels(
                    claude: .off, codex: .aLittle, grok: .normal, agy: .normal,
                    agy3p: .normal, kiro: .off, bedrock: .aLittle
                ),
                preview: true
            )
        ))
        XCTAssertEqual(model.driverTrafficSplit, confirmed)
        XCTAssertEqual(model.displayedDriverTrafficSplit, preview)
        XCTAssertTrue(model.displayedDriverTrafficLevels.preview)

        model.driverTrafficPreviewHover = nil
        model.applyEventForTest(.driverTrafficSplitResult(
            split: confirmed,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(custom: false, lastOn: nil, levels: confirmedLevels, preview: false)
        ))
        XCTAssertEqual(model.displayedDriverTrafficSplit, confirmed)
        XCTAssertNil(model.driverTrafficPreviewSplit)
    }

    @MainActor
    func testFlagOffAndMissingLevelsKeepSteppers() {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-levels-flag-\(UUID().uuidString).sock")
        XCTAssertTrue(model.isDriverTrafficLevelsEnabled)
        model.featureFlags = [
            FeatureFlag(
                name: "driver_traffic_levels",
                description: "",
                category: "dispatch",
                defaultEnabled: true,
                enabled: false,
                capabilityPresent: true
            ),
        ]
        XCTAssertFalse(model.isDriverTrafficLevelsEnabled)

        model.featureFlags = [
            FeatureFlag(
                name: "driver_traffic_levels",
                description: "",
                category: "dispatch",
                defaultEnabled: true,
                enabled: true,
                capabilityPresent: true
            ),
        ]
        model.applyEventForTest(.driverTrafficSplitResult(split: .engineDefault, routing: .empty, levels: .empty))
        XCTAssertFalse(model.isDriverTrafficLevelsEnabled)
    }

    @MainActor
    func testLastOnWorkErrorClearsInFlightSet() {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-levels-last-on-\(UUID().uuidString).sock")
        model.driverTrafficLevelSetInFlight = true
        model.pendingDriverTrafficLevelRequestId = "req-last-on"
        XCTAssertTrue(model.settleDriverTrafficLevelWorkError(
            message: "Grok is the last driver that is on and cannot be set to Off.",
            requestId: "req-last-on"
        ))
        XCTAssertFalse(model.driverTrafficLevelSetInFlight)
        XCTAssertNil(model.pendingDriverTrafficLevelRequestId)
        XCTAssertEqual(
            model.workErrorMessage,
            "Grok is the last driver that is on and cannot be set to Off."
        )
        XCTAssertFalse(model.settleDriverTrafficLevelWorkError(message: "other", requestId: "other"))
    }

    @MainActor
    func testRejectedSetClearsInFlightSoPreviewsStayEnabled() {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-levels-rejected-\(UUID().uuidString).sock")
        XCTAssertFalse(model.engine.simulateConnectedForTesting)
        for index in 0..<EngineClient.maxUnsentActions {
            model.engine.sendLine(["type": "create_product", "name": "pending-\(index)"])
        }
        XCTAssertEqual(model.engine.unsentActionCountForTesting, EngineClient.maxUnsentActions)
        model.setDriverTrafficLevel(.grok, to: .normal)
        XCTAssertFalse(model.driverTrafficLevelSetInFlight)
        XCTAssertNil(model.pendingDriverTrafficLevelRequestId)
        model.previewDriverTrafficLevel(.grok, .aLittle)
        XCTAssertEqual(model.driverTrafficPreviewHover?.0, .grok)
        XCTAssertEqual(model.driverTrafficPreviewHover?.1, .aLittle)
    }

    @MainActor
    func testPreviewIgnoresReversedReplyOrder() throws {
        let model = connectedLevelsModel()
        seedConfirmed(model)
        model.previewDriverTrafficLevel(.grok, .normal)
        let firstId = try XCTUnwrap(model.pendingDriverTrafficPreviewRequestId)
        model.previewDriverTrafficLevel(.grok, .off)
        let secondId = try XCTUnwrap(model.pendingDriverTrafficPreviewRequestId)
        XCTAssertNotEqual(firstId, secondId)

        let grokNormal = DriverTrafficSplit(grok: 28, claude: 0, codex: 9, agy: 27, agy3p: 27, kiro: 0, bedrock: 9)
        model.applyEventForTest(.driverTrafficSplitResult(
            split: grokNormal,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(
                custom: false, lastOn: nil,
                levels: DriverTrafficLevels(
                    claude: .off, codex: .aLittle, grok: .normal, agy: .normal,
                    agy3p: .normal, kiro: .off, bedrock: .aLittle
                ),
                preview: true
            ),
            requestId: firstId
        ))
        XCTAssertEqual(model.displayedDriverTrafficSplit, DriverTrafficLevelsComponentScene.exampleSplit)
        XCTAssertFalse(model.displayedDriverTrafficLevels.preview)

        let grokOff = DriverTrafficSplit(grok: 0, claude: 0, codex: 12, agy: 38, agy3p: 38, kiro: 0, bedrock: 12)
        model.applyEventForTest(.driverTrafficSplitResult(
            split: grokOff,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(
                custom: false, lastOn: nil,
                levels: DriverTrafficLevels(
                    claude: .off, codex: .aLittle, grok: .off, agy: .normal,
                    agy3p: .normal, kiro: .off, bedrock: .aLittle
                ),
                preview: true
            ),
            requestId: secondId
        ))
        XCTAssertEqual(model.displayedDriverTrafficSplit, grokOff)
        XCTAssertTrue(model.displayedDriverTrafficLevels.preview)
        XCTAssertEqual(model.displayedDriverTrafficLevels.levels?.grok, .off)
    }

    @MainActor
    func testPreviewEnterBeforeExitKeepsTheNewerHover() {
        let model = connectedLevelsModel()
        seedConfirmed(model)
        model.previewDriverTrafficLevel(.grok, .normal)
        model.previewDriverTrafficLevel(.grok, .off)
        model.clearDriverTrafficLevelPreview(driver: .grok, level: .normal)
        XCTAssertEqual(model.driverTrafficPreviewHover?.0, .grok)
        XCTAssertEqual(model.driverTrafficPreviewHover?.1, .off)
        model.clearDriverTrafficLevelPreview(driver: .grok, level: .off)
        XCTAssertNil(model.driverTrafficPreviewHover)
        XCTAssertNil(model.driverTrafficPreviewSplit)
    }

    @MainActor
    func testExternalConfirmedChangeInvalidatesPreviewAndRecomputes() throws {
        let model = connectedLevelsModel()
        seedConfirmed(model)
        model.previewDriverTrafficLevel(.grok, .normal)
        let hoverId = try XCTUnwrap(model.pendingDriverTrafficPreviewRequestId)
        model.applyEventForTest(.driverTrafficSplitResult(
            split: DriverTrafficLevelsComponentScene.hoverSplit,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(
                custom: false, lastOn: nil,
                levels: DriverTrafficLevelsComponentScene.hoverLevels,
                preview: true
            ),
            requestId: hoverId
        ))
        XCTAssertEqual(model.displayedDriverTrafficSplit, DriverTrafficLevelsComponentScene.hoverSplit)

        let external = DriverTrafficSplit(grok: 50, claude: 50, codex: 0, agy: 0)
        model.applyEventForTest(.driverTrafficSplitResult(
            split: external,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(
                custom: true, lastOn: nil,
                levels: DriverTrafficLevels(
                    claude: .aLittle, codex: .off, grok: .aLittle, agy: .off,
                    agy3p: .off, kiro: .off, bedrock: .off
                ),
                preview: false
            ),
            requestId: "other-client"
        ))
        XCTAssertEqual(model.driverTrafficSplit, external)
        XCTAssertNil(model.driverTrafficPreviewSplit)
        XCTAssertEqual(model.driverTrafficPreviewHover?.0, .grok)
        XCTAssertEqual(model.driverTrafficPreviewHover?.1, .normal)
        XCTAssertNotEqual(model.pendingDriverTrafficPreviewRequestId, hoverId)
    }

    @MainActor
    func testDisappearClearsPreview() {
        let model = connectedLevelsModel()
        seedConfirmed(model)
        model.previewDriverTrafficLevel(.claude, .aLot)
        XCTAssertNotNil(model.driverTrafficPreviewHover)
        model.clearDriverTrafficLevelPreview()
        XCTAssertNil(model.driverTrafficPreviewHover)
        XCTAssertNil(model.pendingDriverTrafficPreviewRequestId)
    }

    @MainActor
    func testPreviewCaptionDoesNotChangeControlHeight() throws {
        let levels = DriverTrafficLevelsComponentScene.makeView(state: "levels", size: CGSize(width: 780, height: 560))
        let hover = DriverTrafficLevelsComponentScene.makeView(state: "hover", size: CGSize(width: 780, height: 560))
        let levelsHeight = fittingHeight(of: levels, width: 780)
        let hoverHeight = fittingHeight(of: hover, width: 780)
        guard levelsHeight > 0 else {
            throw XCTSkip("host did not lay the view out; offscreen SwiftUI sizing unavailable")
        }
        XCTAssertEqual(levelsHeight, hoverHeight, accuracy: 1)
    }

    func testLevelsRowColumnBudgetFitsMinimumSettingsCard() {
        let columns = DriverTrafficRowMetrics.nameMinWidth
            + CGFloat(DriverTrafficLevel.allCases.count) * DriverTrafficRowMetrics.radioColumnWidth
            + DriverTrafficRowMetrics.percentColumnWidth
            + DriverTrafficRowMetrics.effectiveWidth
            + DriverTrafficRowMetrics.shareBarWidth
        // name, radios, percent, effective, spacer, share bar — one gutter
        // between each neighbouring pair.
        let gutters = CGFloat(4 + DriverTrafficLevel.allCases.count) * DriverTrafficRowMetrics.columnSpacing
        XCTAssertGreaterThanOrEqual(DriverTrafficRowMetrics.shareBarWidth, 40)
        XCTAssertLessThanOrEqual(
            columns + gutters,
            480,
            "row columns must fit the grouped card at the 560-pt settings minimum"
        )
    }

    @MainActor
    func testClaudeTogetherWithAgy3pWarningIsShown() throws {
        let model = connectedLevelsModel()
        model.driverTrafficSplit = DriverTrafficLevelsComponentScene.claudeAgy3pSplit
        model.driverTrafficLevels = DriverTrafficLevelsStatus(
            custom: false, lastOn: nil,
            levels: DriverTrafficLevelsComponentScene.claudeAgy3pLevels,
            preview: false
        )
        model.driverTrafficLevelsKnown = true
        let host = hosted(DriverTrafficLevelsControl().environmentObject(model), width: 780)
        AccessibilityTestHelpers.withAccessibilityTree {
            host.layoutSubtreeIfNeeded()
            let warning = AccessibilityTestHelpers.findIdentifier(
                "driver-traffic-claude-agy3p-warning", in: host
            ) ?? AccessibilityTestHelpers.findFirst(in: host) { node in
                AccessibilityTestHelpers.label(of: node)?
                    .contains("Claude and Antigravity (Claude) both have a share") == true
            }
            XCTAssertNotNil(warning)
        }
    }

    @MainActor
    func testLevelRadiosAreIndividuallyLabeledForVoiceOver() throws {
        let model = connectedLevelsModel()
        seedConfirmed(model)
        model.driverEffectiveRouting = DriverEffectiveRouting(
            effective: DriverTrafficSplit(grok: 100, claude: 0, codex: 0, agy: 0),
            exclusions: [],
            allUnavailable: false
        )
        let host = hosted(DriverTrafficLevelsControl().environmentObject(model), width: 780)
        try AccessibilityTestHelpers.withAccessibilityTree {
            host.layoutSubtreeIfNeeded()
            let grokAlot = AccessibilityTestHelpers.findButton(labeled: "Grok, A lot", in: host)
            XCTAssertNotNil(grokAlot, "each level radio must be individually reachable")
            XCTAssertTrue(AccessibilityTestHelpers.isSelected(try XCTUnwrap(grokAlot)))
            XCTAssertNotNil(AccessibilityTestHelpers.findButton(labeled: "Grok, Off", in: host))
            XCTAssertNotNil(AccessibilityTestHelpers.findButton(labeled: "Claude, Off", in: host))
            let grokRow = AccessibilityTestHelpers.findFirst(in: host) { node in
                AccessibilityTestHelpers.label(of: node)?.contains("Grok, A lot, 60 percent") == true
            }
            XCTAssertNotNil(grokRow)
            XCTAssertTrue(
                AccessibilityTestHelpers.label(of: try XCTUnwrap(grokRow))?.contains("effective 100%") == true
            )
        }
    }

    @MainActor
    private func connectedLevelsModel() -> ChatViewModel {
        let model = ChatViewModel(socketPath: "/tmp/boss-driver-levels-\(UUID().uuidString).sock")
        model.engine.simulateConnectedForTesting = true
        return model
    }

    @MainActor
    private func seedConfirmed(_ model: ChatViewModel) {
        model.applyEventForTest(.driverTrafficSplitResult(
            split: DriverTrafficLevelsComponentScene.exampleSplit,
            routing: .empty,
            levels: DriverTrafficLevelsStatus(
                custom: false, lastOn: nil,
                levels: DriverTrafficLevelsComponentScene.exampleLevels,
                preview: false
            )
        ))
    }

    @MainActor
    private func hosted<Content: View>(_ view: Content, width: CGFloat) -> NSHostingView<Content> {
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: width, height: 560)
        host.layoutSubtreeIfNeeded()
        return host
    }

    @MainActor
    private func fittingHeight<Content: View>(of view: Content, width: CGFloat) -> CGFloat {
        let host = NSHostingView(rootView: view)
        host.frame = NSRect(x: 0, y: 0, width: width, height: 10)
        host.layoutSubtreeIfNeeded()
        return host.fittingSize.height
    }
}
