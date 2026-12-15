import Foundation
import XCTest
@testable import Boss

@MainActor
final class DriverCreditStateTests: XCTestCase {
    func testCreditStatesKeepQuotaFiguresAndOnlyPositiveEnabledCreditsReleaseTheRow() throws {
        for (enabled, balance, available) in [(true, 20000, true), (true, 0, false), (false, 20000, false)] {
            let outcome = try XCTUnwrap(DriverQuotaOutcome.decode([
                "state": "reading", "used_percent": 100, "window": ["kind": "weekly"],
                "resets_at_epoch_s": 2000, "credits": ["enabled": enabled, "remaining_credits": balance]
            ]))
            guard case .reading(let reading) = outcome else { return XCTFail("reading") }
            XCTAssertEqual(reading.usedPercent, 100)
            XCTAssertEqual(reading.credits?.available, available)
            let entry = DriverQuotaEntry(driver: "agy-3p", observedAtEpochS: 1000, outcome: outcome)
            let row = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false)
            XCTAssertEqual(row.creditsAvailable, available)
            XCTAssertEqual(row.statusText == "Running on AI credits", available)
            XCTAssertEqual(row.pauseUntil == nil, available)
            XCTAssertTrue(reading.credits!.summary.contains(enabled ? "Enabled" : "Disabled"))
            XCTAssertEqual(DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
                                         creditAware: false).creditsAvailable, false)
            XCTAssertEqual(DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
                                         providerHeld: true).statusText, "Paused by provider")
            XCTAssertFalse(DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1901), checking: false).creditsAvailable)
        }
    }

    func testMalformedCreditFieldsStayUnknown() {
        let malformed: [Any] = [-1, 0.5, "20000", true, NSNull()]
        for value in malformed {
            let state = DriverCreditState.decode(["enabled": true, "remaining_credits": value])
            XCTAssertNil(state?.balance)
            XCTAssertEqual(state?.available, false)
        }
        XCTAssertNil(DriverCreditState.decode(["enabled": 1, "remaining_credits": 20000])?.enabled)
        XCTAssertNil(DriverCreditState.decode(nil))
    }
}
