import BossClientKit
import GRPCCore
import SwiftUI
import XCTest

@testable import BossIOS

@MainActor
final class SimulatorCaptureTests: XCTestCase {
    func testParseReadsSceneAndAppearance() {
        let capture = SimulatorCapture.parse([
            "Boss", "--capture-scene", "pairing-expired", "--capture-appearance", "dark",
        ])
        XCTAssertEqual(capture?.scene, .pairingExpired)
        XCTAssertEqual(capture?.flags.colorScheme, .dark)
        XCTAssertNil(SimulatorCapture.parse(["Boss"]))
    }

    func testPairingFreshShowsTheEmptyForm() async {
        let capture = SimulatorCapture(scene: .pairingFresh)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertFalse(model.loadFailed)
        XCTAssertNil(model.pairingError)
        XCTAssertNil(model.credentials)
    }

    func testExpiredPairingLinkShowsTheInlineError() async {
        let capture = SimulatorCapture(scene: .pairingExpired)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertEqual(
            model.pairingError,
            "This pairing link is invalid or has already been used. Generate a new one with bossctl devices pair.")
    }

    func testLoadFailureKeepsTheSavedPairingAndOffersRetry() async {
        let capture = SimulatorCapture(scene: .pairingLoadFailed)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertTrue(model.loadFailed)
        XCTAssertEqual(
            model.pairingError,
            "Could not load the saved pairing. Unlock this iPhone and retry.")
        XCTAssertNil(model.credentials)
    }

    func testConnectingBannerUsesTheFixtureWatch() async {
        let capture = SimulatorCapture(scene: .bannerConnecting)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(model.banner, .info("Connecting to Studio…"))
        XCTAssertEqual(model.credentials?.engineName, "Studio")
        model.unpair()
    }

    func testLiveBannerIsHiddenWhenTheFixtureEngineIsHealthy() async {
        let capture = SimulatorCapture(scene: .bannerLive)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.connectionStatus, .live)
        XCTAssertEqual(model.banner, .hidden)
        XCTAssertEqual(model.engineStatus?.engineVersion, "0.0.0-dev")
        model.unpair()
    }

    func testUnavailableBannerShowsTheFixtureFailure() async {
        let capture = SimulatorCapture(scene: .bannerUnavailable)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.banner, .error("Lost the connection to Studio."))
        model.unpair()
    }

    func testSessionSheetReportsATerminalFailureAsDisconnected() async {
        let capture = SimulatorCapture(scene: .sessionUnavailable)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(
            DeviceSessionSheet.healthLabel(status: model.connectionStatus, engine: model.engineStatus),
            "Disconnected")
        model.unpair()
    }

    func testSessionSheetNeverReportsConnectingAfterATerminalStatus() {
        XCTAssertEqual(
            DeviceSessionSheet.healthLabel(status: .upgradeRequired(message: "old"), engine: nil),
            "Update required")
        XCTAssertEqual(DeviceSessionSheet.healthLabel(status: .unauthorized, engine: nil), "Unpaired")
        XCTAssertEqual(DeviceSessionSheet.healthLabel(status: .connecting, engine: nil), "Connecting")
    }
}
