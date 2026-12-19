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
}
