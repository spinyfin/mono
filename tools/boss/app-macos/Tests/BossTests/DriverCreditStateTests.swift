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
                                         providerHoldReported: true).statusText.hasPrefix("Paused by provider"), available)
            XCTAssertFalse(DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 2801), checking: false).creditsAvailable)
        }
    }

    func testCodexCreditsReportBalanceAndReleaseTheRowOnlyWhileFresh() throws {
        let now = Date(timeIntervalSince1970: 1000)
        for payable in [true, false] {
            var raw: [String: Any] = [
                "state": "reading", "used_percent": 100, "window": ["kind": "weekly"],
                "resets_at_epoch_s": 5000,
                "credits": ["remaining_credits": payable ? 30091 : 0,
                            "codex": ["unlimited": false, "payable": payable]]
            ]
            if payable { raw["display_only_reason"] = "Running on ChatGPT credits" }
            let outcome = try XCTUnwrap(DriverQuotaOutcome.decode(raw))
            let entry = DriverQuotaEntry(driver: "codex", observedAtEpochS: 1000, outcome: outcome)
            let row = DriverQuotaRow(entry: entry, now: now, checking: false)
            XCTAssertEqual(row.statusText == "On credits", payable)
            XCTAssertEqual(row.pauseUntil == nil, payable)
            let summary = try XCTUnwrap(row.creditSummary)
            XCTAssertTrue(summary.hasPrefix("ChatGPT credits: "))
            XCTAssertEqual(summary.contains("exhausted"), !payable)
            let stale = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 2826), checking: false)
            XCTAssertNotEqual(stale.statusText, "On credits")
        }
    }

    func testQuotaConditionsKeepCountdownWithoutUsableCredits() throws {
        let condition = EngineCondition(kind: "driver_quota_exhausted", scopeKind: "driver", scopeTarget: "agy-3p",
            sinceEpochS: 1000, lastSeenEpochS: 1000, evidence: "Weekly quota exhausted", recommendedHandling: "Wait")
        for (flag, balance) in [(true, 0), (false, 20000)] {
            let outcome = try XCTUnwrap(DriverQuotaOutcome.decode([
                "state": "reading", "used_percent": 100, "window": ["kind": "weekly"],
                "resets_at_epoch_s": 5000, "credits": ["enabled": true, "remaining_credits": balance]
            ]))
            let entry = DriverQuotaEntry(driver: "agy-3p", observedAtEpochS: 1000, outcome: outcome)
            let row = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
                creditAware: flag, providerHoldReported: DriverQuotaRow.hasProviderHold(driver: entry.driver, conditions: [condition]))
            XCTAssertTrue(row.statusText.hasPrefix("Paused until "))
            XCTAssertFalse(row.explanation.contains("provider refused"))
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
    func testClaudeVoiceOverMatchesMonetarySummaryAndExpiresTheRunningNote() throws {
        let now = Date(timeIntervalSince1970: 2000)
        let reading = DriverQuotaReading(usedPercent: 100, window: .weekly,
            resetsAtEpochS: 10000, source: "fixture", displayOnlyReason: "Running on usage credits",
            credits: DriverCreditState(enabled: true, claude: .init(remainingUSDCents: 221005, payable: true)))
        for (observed, fresh) in [(1990, true), (174, false), (2001, false)] {
            let entry = DriverQuotaEntry(driver: "claude", observedAtEpochS: observed, outcome: .reading(reading))
            let row = DriverQuotaRow(entry: entry, now: now, checking: false)
            XCTAssertTrue(row.accessibilityValue.contains(try XCTUnwrap(row.creditSummary)))
            XCTAssertTrue(row.accessibilityValue.contains("monthly headroom remaining"))
            XCTAssertFalse(row.accessibilityValue.contains("AI Credit Overages"))
            XCTAssertEqual(row.accessibilityValue.contains("Running on usage credits"), fresh)
            XCTAssertEqual(reading.currentDisplayReason(now: now, observedAtEpochS: observed) != nil, fresh)
            XCTAssertEqual(row.statusText == "On credits", fresh)
        }
    }

    func testMalformedMonetaryHeadroomNeverAuthorizesCredits() {
        for value in [-1, 0.5, "221005", true, NSNull()] as [Any] {
            let state = DriverCreditState.decode(["enabled": true,
                "claude": ["remaining_usd_cents": value, "payable": true]])
            XCTAssertNil(state?.claude?.remainingUSDCents)
            XCTAssertEqual(state?.available, false)
        }
        let state = DriverCreditState.decode(["enabled": 1,
            "claude": ["remaining_usd_cents": 221005, "payable": 1]])
        XCTAssertNil(state?.enabled)
        XCTAssertNil(state?.claude?.payable)
        XCTAssertEqual(state?.available, false)
    }

}
