import Foundation
import XCTest
@testable import Boss

@MainActor
final class DriverCreditStateTests: XCTestCase {
    func testCreditStatesKeepQuotaFiguresAndDoNotInferAPauseWithoutDispatch() throws {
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
            XCTAssertEqual(row.statusText, "OK")
            XCTAssertNil(row.pauseUntil)
            XCTAssertTrue(reading.credits!.summary.contains(enabled ? "Enabled" : "Disabled"))
        }
    }

    func testCodexCreditsReportBalanceWithoutInferringAPause() throws {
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
            XCTAssertEqual(row.statusText, "OK")
            XCTAssertNil(row.pauseUntil)
            let summary = try XCTUnwrap(row.creditSummary)
            XCTAssertTrue(summary.hasPrefix("ChatGPT credits: "))
            XCTAssertEqual(summary.contains("exhausted"), !payable)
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
            XCTAssertEqual(row.statusText, "OK")
        }
    }

    func testCardStatusMatchesEngineDispatchForEveryCreditDriverAndHold() throws {
        let now = Date(timeIntervalSince1970: 1_000)
        let reset = 5_000
        let cases: [(DriverDispatchState, String, Int?, String)] = [
            (.runningOnCredits, "Running on credits", nil, "does not pause dispatch"),
            (.waitingForFreshCredits, "Waiting for a fresh credit check", nil, "too old to rely on"),
            (.quotaHeld, "Paused until ", reset, "no capacity"),
            (.providerRefusal, "Paused by provider", reset, "refused a request"),
            (.billingLimit, "Paused by provider", reset, "spending-limit"),
            (.credentials, "Not signed in", nil, "Sign in on the host"),
            (.cliAdmission, "CLI refused", nil, "CLI admission refused"),
            (.pacingHeld, "Paused until ", reset, "short-window"),
            (.unknown, "Paused until ", reset, "engine hold"),
        ]
        let pauseStates: Set<DriverDispatchState> = [
            .quotaHeld, .pacingHeld, .providerRefusal, .billingLimit, .unknown,
        ]
        for driver in ["agy", "agy-3p", "claude", "codex"] {
            let outcome = try XCTUnwrap(DriverQuotaOutcome.decode([
                "state": "reading", "used_percent": 100, "window": ["kind": "weekly"],
                "resets_at_epoch_s": reset,
                "credits": driver == "codex"
                    ? ["remaining_credits": 11_257, "codex": ["unlimited": false, "payable": true]]
                    : driver == "claude"
                    ? ["enabled": true, "claude": ["remaining_usd_cents": 221_005, "payable": true]]
                    : ["enabled": true, "remaining_credits": 11_257],
            ]))
            let entry = DriverQuotaEntry(driver: driver, observedAtEpochS: 1_000, outcome: outcome)
            for (state, status, until, explanationNeedle) in cases {
                let dispatch = DriverDispatchStatus(
                    driver: driver, state: state,
                    explanation: explanationNeedle, untilEpochS: until)
                let row = DriverQuotaRow(entry: entry, now: now, checking: false, dispatch: dispatch)
                XCTAssertTrue(row.statusText.hasPrefix(status), "\(driver) \(state) \(row.statusText)")
                XCTAssertEqual(row.pauseUntil, pauseStates.contains(state) ? until : nil)
                XCTAssertEqual(row.explanation, explanationNeedle)
                XCTAssertEqual(row.statusIsHold, state.holdsDispatch)
            }
            let missing = DriverQuotaRow(entry: entry, now: now, checking: false)
            XCTAssertEqual(missing.statusText, "OK", "\(driver) must not infer a pause without dispatch")
            XCTAssertNil(missing.pauseUntil)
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
