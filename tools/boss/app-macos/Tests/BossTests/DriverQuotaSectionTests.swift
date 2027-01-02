import AppKit
import SwiftUI
import XCTest

@testable import Boss

/// Tests for the Engine pane's driver-quota rendering.
///
/// The property under test throughout is the one the feature exists for:
/// **a failed, missing, or stale reading must never render as a healthy
/// figure.** Each test below pins one way that could go wrong.
final class DriverQuotaSectionTests: XCTestCase {
    func testPartialRefreshFooterNamesRetriedDriversAndRecentSuccesses() {
        let decoded = DriverQuotaSnapshot.decode(["refresh_result": [
            "refreshed": ["agy", "agy-3p"], "checked_recently": ["codex"], "retry_backoff": [],
        ]])
        XCTAssertEqual(decoded.refreshResult?.text,
            "Refreshed Antigravity, Antigravity (Claude); others checked recently")
        let backoff = DriverQuotaSnapshot.decode(["refresh_result": [
            "refreshed": [], "checked_recently": ["codex"], "retry_backoff": ["agy"],
        ]])
        XCTAssertEqual(backoff.refreshResult?.text,
            "Checked very recently; Retry Antigravity in a few seconds")
        XCTAssertNil(DriverQuotaSnapshot.decode([:]).refreshResult)
        var aged = decoded
        aged.generatedAtEpochS = 1000
        XCTAssertTrue(aged.footerText(now: Date(timeIntervalSince1970: 1120)).hasPrefix("Checked 2 min ago · Refreshed"))
    }

    func testKiroPlanCreditsRenderAsAReadingAndFailuresRemainWarnings() {
        let now = Date(timeIntervalSince1970: 1000)
        let decoded = snapshot([
            "generated_at_epoch_s": 1000,
            "entries": [["driver": "kiro", "observed_at_epoch_s": 1000,
                "outcome": ["state": "reading", "used_percent": 0.2,
                    "window": ["kind": "other", "minutes": 0], "resets_at_text": "2027-01-01",
                    "source": "kiro-cli chat --v3 /usage (private PTY)",
                    "display_only_reason": "Plan credits only; trial and add-on credits may extend usage."]]],
        ])
        let entry = DriverQuotaSection.roster(from: decoded).first { $0.driver == "kiro" }!
        XCTAssertEqual(entry.outcome.headline(checking: false), "0.2% used")
        XCTAssertFalse(entry.outcome.showsWarning)
        guard case .reading(var reading) = entry.outcome else { return XCTFail("Kiro reading") }
        XCTAssertEqual(reading.resetsText(now: now), "resets 2027-01-01")
        XCTAssertNotNil(reading.displayOnlyReason)
        reading.usedPercent = 100
        XCTAssertNil(reading.bindingWindow(now: now, observedAtEpochS: 1000), "plan exhaustion cannot establish that bonus pools are exhausted")
        for kind in ["probe_failed", "not_authenticated", "unparseable", "timeout"] {
            let failure = DriverQuotaOutcome.decode(["state": "unavailable", "kind": kind, "reason": "Kiro quota check failed"])
            XCTAssertTrue(failure?.showsWarning == true)
            XCTAssertNotEqual(failure?.headline(checking: false), "0% used")
        }
    }

    @MainActor
    func testHealthyWeekDoesNotHideExhaustedFiveHourWindow() {
        let now = Date(timeIntervalSince1970: 1000)
        let snapshot = BossDriverQuotaCapture.snapshot(now: 1000)
        XCTAssertEqual(snapshot.entries.map(\.driver), ["agy", "agy-3p", "kiro"])
        guard case .reading(let kiro) = snapshot.entries[2].outcome else { return XCTFail("Kiro reading") }
        XCTAssertEqual(kiro.displayWindows[0].title, "Plan credits (20.07 of 9326)")
        XCTAssertFalse(kiro.displayWindows[0].appliesToDispatch)
        XCTAssertFalse(snapshot.entries[2].outcome.showsWarning)
        guard case .reading(var reading) = snapshot.entries[0].outcome else { return XCTFail("reading") }
        XCTAssertEqual(reading.displayWindows.count, 2)
        let roster = DriverQuotaSection.roster(from: snapshot)
        XCTAssertEqual(roster.map(\.driver), DriverSlug.allCases.map(\.rawValue).sorted())
        let pending = roster.filter { $0.outcome == .pending }
        XCTAssertEqual(pending.count, 3)
        for entry in pending {
            XCTAssertEqual(entry.outcome, .pending)
            XCTAssertEqual(entry.outcome.headline(checking: true), "Checking…")
        }
        XCTAssertEqual(reading.usedPercent, 26.3)
        XCTAssertEqual(reading.bindingWindow(now: now, observedAtEpochS: 1000)?.id, "gemini-5h")
        XCTAssertEqual(reading.windows[1].title, "Gemini Models · Five-hour")
        XCTAssertNotNil(reading.windows[1].reading.resetsText(now: now))
        reading.windows[0].reading.usedPercent = 100
        XCTAssertEqual(reading.bindingWindow(now: now, observedAtEpochS: 1000)?.id, "gemini-weekly")
        reading.windows[0].reading.usedPercent = 26.3
        reading.windows[1].reading.resetsAtEpochS = 999
        XCTAssertNil(reading.bindingWindow(now: now, observedAtEpochS: 1000), "past five-hour reset must not block Gemini")
        guard case .reading(var thirdParty) = snapshot.entries[1].outcome else { return XCTFail("agy-3p reading") }
        XCTAssertEqual(thirdParty.windows.map(\.id), ["3p-weekly", "3p-5h"])
        XCTAssertNil(thirdParty.bindingWindow(now: now, observedAtEpochS: 1000))
        thirdParty.windows[1].reading.usedPercent = 100
        XCTAssertEqual(thirdParty.bindingWindow(now: now, observedAtEpochS: 1000)?.id, "3p-5h")
        XCTAssertNil(reading.bindingWindow(now: now, observedAtEpochS: 1000), "agy-3p exhaustion must not bind the Gemini row")
    }

    @MainActor
    func testCompactSummaryUsesBindingLimitAndEngineWorkerCounts() {
        let now = Date(timeIntervalSince1970: 1000)
        let snapshot = BossDriverQuotaCapture.snapshot(now: 1000)
        let dispatch = DriverDispatchStatus(
            driver: "agy", state: .quotaHeld,
            explanation: "Paused: Gemini Models 5h quota exhausted (100% used).", untilEpochS: 7662)
        let row = DriverQuotaRow(entry: snapshot.entries[0], now: now, checking: true,
            pacing: snapshot.pacing[0], dispatch: dispatch)
        XCTAssertEqual(row.summaryWindow?.id, "gemini-5h")
        XCTAssertEqual(row.workersText, "0 of 0 workers")
        XCTAssertEqual(row.pauseUntil, 7662)
        XCTAssertTrue(row.statusText.hasPrefix("Paused until "))
        XCTAssertFalse(row.explanation.contains("ceiling"))
        XCTAssertFalse(row.explanation.contains("worker-h"))
        let roster = DriverQuotaSection.roster(from: snapshot)
        let claudeEntry = roster.first { $0.driver == "claude" }!
        let claudePacing = snapshot.pacing.first { $0.driver == "claude" }
        let claude = DriverQuotaRow(entry: claudeEntry, now: now, checking: true, pacing: claudePacing)
        XCTAssertEqual(claude.statusText, "Paced")
        XCTAssertEqual(claude.workersText, "1 of 2 workers")
        let pending = DriverQuotaRow(entry: claudeEntry, now: now, checking: true)
        XCTAssertEqual(pending.statusText, "—", "An unread driver must not claim healthy quota")
    }

    @MainActor
    func testCompactSummaryUsesPacingWindowBeforeLargestPercentage() {
        let now = Date(timeIntervalSince1970: 1000)
        let snapshot = BossDriverQuotaCapture.snapshot(now: 1000)
        guard case .reading(var reading) = snapshot.entries[0].outcome else { return XCTFail("reading") }
        reading.windows[0].reading.usedPercent = 90
        reading.windows[1].reading.usedPercent = 40
        var pacing = snapshot.pacing[0]
        pacing.cap = 2
        pacing.groups[0].cap = 2
        let entry = DriverQuotaEntry(driver: "agy", observedAtEpochS: 1000, outcome: .reading(reading))
        let paced = DriverQuotaRow(entry: entry, now: now, checking: false, pacing: pacing)
        XCTAssertEqual(paced.summaryWindow?.id, "gemini-5h")
        XCTAssertEqual(paced.statusText, "Paced")
        let unpaced = DriverQuotaRow(entry: entry, now: now, checking: false)
        XCTAssertEqual(unpaced.summaryWindow?.id, "gemini-weekly")
        XCTAssertEqual(reading.displayWindows.count, 2, "All limits remain available")
    }

    func testMultipleWindowWirePayloadAndMalformedExtraWindow() {
        var payload: [String: Any] = ["state": "reading", "used_percent": 26.3,
            "window": ["kind": "weekly"], "source": "fixture",
            "windows": [["id": "gemini-5h", "label": "5h", "model_group": "Gemini Models",
                         "applies_to_dispatch": true, "used_percent": 100,
                         "window": ["kind": "other", "minutes": 300], "resets_at_epoch_s": 5000,
                         "source": "agy --print /usage"]]]
        guard case .reading(let reading) = DriverQuotaOutcome.decode(payload) else { return XCTFail("reading") }
        XCTAssertEqual(reading.windows.count, 1)
        XCTAssertEqual(reading.windows[0].reading.usedPercent, 100)
        XCTAssertEqual(reading.windows[0].reading.resetsAtEpochS, 5000)
        payload["windows"] = [["id": "broken"]]
        XCTAssertNil(DriverQuotaOutcome.decode(payload), "never show a healthy partial quota")
    }

    func testUnknownResetStopsClaimingAnActiveBlockAfterTheReprobeInterval() {
        let reading = reading(percent: 100)
        XCTAssertNotNil(reading.bindingWindow(now: Date(timeIntervalSince1970: 1100), observedAtEpochS: 1000))
        XCTAssertNil(reading.bindingWindow(now: Date(timeIntervalSince1970: 1900), observedAtEpochS: 1000))
    }

    private func snapshot(_ json: [String: Any]) -> DriverQuotaSnapshot {
        DriverQuotaSnapshot.decode(json)
    }

    // MARK: - Decoding

    func testDecodesRealEngineSnapshot() {
        let decoded = snapshot([
            "entries": [
                [
                    "driver": "claude",
                    "observed_at_epoch_s": 1_787_000_000,
                    "outcome": [
                        "state": "reading",
                        "used_percent": 3.0,
                        "window": ["kind": "weekly"],
                        "resets_at_text": "Aug 25 at 7pm (America/Chicago)",
                        "source": "claude -p /usage",
                    ],
                ],
                [
                    "driver": "codex",
                    "observed_at_epoch_s": 1_787_000_001,
                    "outcome": ["state": "unavailable", "kind": "timeout", "reason": "no answer within 25s"],
                ],
            ],
            "generated_at_epoch_s": 1_787_000_002,
            "refresh_throttled": false,
        ])

        XCTAssertEqual(decoded.entries.count, 2)
        XCTAssertEqual(decoded.generatedAtEpochS, 1_787_000_002)
        guard case .reading(let reading) = decoded.entries[0].outcome else {
            return XCTFail("expected a reading for claude")
        }
        XCTAssertEqual(reading.usedPercent, 3.0)
        XCTAssertEqual(reading.window, .weekly)
        XCTAssertEqual(reading.source, "claude -p /usage")
        guard case .unavailable(let kind, _) = decoded.entries[1].outcome else {
            return XCTFail("expected a failure for codex")
        }
        XCTAssertEqual(kind, .timeout)
        XCTAssertTrue(decoded.dispatch.isEmpty)
    }

    func testDecodesEngineDispatchHoldAndDoesNotInferPauseFromCredits() {
        let decoded = snapshot([
            "entries": [[
                "driver": "agy-3p", "observed_at_epoch_s": 1000,
                "outcome": [
                    "state": "reading", "used_percent": 100, "window": ["kind": "weekly"],
                    "resets_at_epoch_s": 5000, "source": "agy --print /usage",
                    "credits": ["enabled": true, "remaining_credits": 11_257],
                ],
            ]],
            "dispatch": [[
                "driver": "agy-3p", "state": "waiting_for_fresh_credits",
                "explanation": "Waiting for a fresh credit check. The last credit reading is too old to rely on.",
            ]],
        ])
        XCTAssertEqual(decoded.dispatch.first?.state, .waitingForFreshCredits)
        let entry = decoded.entries[0]
        let row = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
            dispatch: decoded.dispatch.first)
        XCTAssertEqual(row.statusText, "Waiting for a fresh credit check")
        XCTAssertNil(row.pauseUntil)
        XCTAssertTrue(row.statusIsHold)
        let without = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false)
        XCTAssertEqual(without.statusText, "OK")
        XCTAssertNil(without.pauseUntil)
    }

    func testUnknownDispatchStateStillRendersAsAHold() {
        let decoded = snapshot([
            "entries": [[
                "driver": "claude", "observed_at_epoch_s": 1000,
                "outcome": [
                    "state": "reading", "used_percent": 40, "window": ["kind": "weekly"],
                    "source": "claude -p /usage",
                ],
            ]],
            "dispatch": [[
                "driver": "claude", "state": "future_hold",
                "explanation": "Held until the provider window resumes.",
                "until_epoch_s": 5000,
            ]],
        ])
        XCTAssertEqual(decoded.dispatch.first?.state, .unknown)
        XCTAssertEqual(decoded.dispatch.first?.explanation, "Held until the provider window resumes.")
        XCTAssertEqual(decoded.dispatch.first?.untilEpochS, 5000)
        let entry = decoded.entries[0]
        let row = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
            dispatch: decoded.dispatch.first)
        XCTAssertTrue(row.statusText.hasPrefix("Paused until "))
        XCTAssertEqual(row.pauseUntil, 5000)
        XCTAssertTrue(row.statusIsHold)
        XCTAssertEqual(row.explanation, "Held until the provider window resumes.")
    }

    func testOlderEngineCapZeroFallbackShowsPaused() {
        let entry = DriverQuotaEntry(
            driver: "claude", observedAtEpochS: 1000,
            outcome: .reading(DriverQuotaReading(usedPercent: 40, window: .weekly, source: "fixture")))
        let paused = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
            pacing: DriverPacingStatus(driver: "claude", cap: 0, activeWorkers: 0,
                reason: "Short-window allowance has no capacity"))
        XCTAssertEqual(paused.statusText, "Paused")
        let paced = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1000), checking: false,
            pacing: DriverPacingStatus(driver: "claude", cap: 2, activeWorkers: 1,
                reason: "Up to 2 workers"))
        XCTAssertEqual(paced.statusText, "Paced")
    }

    /// A malformed `reading` (no percentage) must be rejected outright.
    /// Half-decoding it into a zero is the exact failure mode this feature
    /// must not have.
    func testReadingWithoutAPercentageIsRejectedRatherThanTreatedAsZero() {
        let decoded = snapshot([
            "entries": [[
                "driver": "grok",
                "observed_at_epoch_s": 1,
                "outcome": ["state": "reading", "window": ["kind": "weekly"], "source": "x"],
            ]],
            "generated_at_epoch_s": 2,
        ])
        XCTAssertTrue(decoded.entries.isEmpty)
    }

    func testUnknownOutcomeStateIsDropped() {
        let decoded = snapshot([
            "entries": [["driver": "grok", "observed_at_epoch_s": 1, "outcome": ["state": "who_knows"]]],
        ])
        XCTAssertTrue(decoded.entries.isEmpty)
    }

    func testUnknownFailureKindFallsBackToAFailureNotToASuccess() {
        let decoded = snapshot([
            "entries": [[
                "driver": "grok",
                "observed_at_epoch_s": 1,
                "outcome": ["state": "unavailable", "kind": "brand_new_kind", "reason": "hmm"],
            ]],
        ])
        guard case .unavailable(let kind, _) = decoded.entries.first?.outcome else {
            return XCTFail("expected a failure")
        }
        XCTAssertEqual(kind, .probeFailed)
    }

    func testEmptyPayloadDecodesAsNeverChecked() {
        let decoded = snapshot([:])
        XCTAssertTrue(decoded.neverChecked)
        XCTAssertTrue(decoded.entries.isEmpty)
        XCTAssertFalse(decoded.refreshThrottled)
    }

    // MARK: - Roster

    func testAgyReadingAndNotReportedMapping() {
        let payload: [String: Any] = [
            "driver": "agy", "observed_at_epoch_s": 1795212000,
            "outcome": ["state": "reading", "used_percent": 0.8423,
                        "window": ["kind": "weekly"], "resets_at_epoch_s": 1795567941,
                        "source": "agy --print /usage (Gemini weekly)"],
        ]
        let entry = DriverQuotaEntry.decode(payload)
        XCTAssertEqual(entry?.displayName, DriverSlug.agy.displayName)
        guard case .reading(let reading) = entry?.outcome else { return XCTFail("expected agy reading") }
        XCTAssertEqual(reading.usedPercent, 0.8423)
        XCTAssertEqual(reading.window, .weekly)
        XCTAssertEqual(reading.resetsAtEpochS, 1795567941)
        let missing = DriverQuotaOutcome.decode([
            "state": "unavailable", "kind": "not_reported", "reason": "Quota not reported by agy",
        ])
        XCTAssertEqual(missing, .unavailable(kind: .notReported, reason: "Quota not reported by agy"))
        XCTAssertEqual(missing?.headline(checking: false), "Quota not reported")
    }

    func testRosterAlwaysCoversEveryDriverEvenWhenTheEngineOmitsOne() {
        let decoded = snapshot([
            "entries": [[
                "driver": "claude",
                "observed_at_epoch_s": 10,
                "outcome": ["state": "reading", "used_percent": 1, "window": ["kind": "weekly"], "source": "s"],
            ]],
            "generated_at_epoch_s": 11,
        ])
        let roster = DriverQuotaSection.roster(from: decoded)
        XCTAssertEqual(roster.map(\.driver), DriverSlug.allCases.map(\.rawValue).sorted())
        for slug in ["agy", "agy-3p", "codex", "grok", "kiro"] {
            let entry = roster.first { $0.driver == slug }
            guard case .unavailable = entry?.outcome else {
                return XCTFail("\(slug) must be shown as unavailable, never quietly skipped")
            }
        }
    }

    func testRosterOnAnEmptySnapshotSaysNotCheckedRatherThanFailed() {
        let roster = DriverQuotaSection.roster(from: .empty)
        XCTAssertEqual(roster.map(\.driver), DriverSlug.allCases.map(\.rawValue).sorted())
        for entry in roster {
            if ["bedrock", "openrouter"].contains(entry.driver) {
                XCTAssertEqual(entry.outcome, .notTracked)
                XCTAssertEqual(entry.outcome.headline(checking: false), "No spend data")
                XCTAssertEqual(entry.outcome.headline(checking: true), "No spend data")
                XCTAssertFalse(entry.outcome.showsWarning)
                continue
            }
            guard case .pending = entry.outcome else {
                return XCTFail("nothing should render as a reading or a failure before the first check")
            }
            XCTAssertEqual(entry.outcome.headline(checking: false), "Not checked yet")
            XCTAssertEqual(entry.outcome.headline(checking: true), "Checking…")
            XCTAssertFalse(entry.outcome.showsWarning, "not-yet-known must not share the failure glyph")
        }
    }

    // MARK: - Presentation

    func testWholePercentagesRenderWithoutASpuriousDecimal() {
        XCTAssertEqual(reading(percent: 3).usedPercentText, "3%")
        XCTAssertEqual(reading(percent: 0).usedPercentText, "0%")
        XCTAssertEqual(reading(percent: 12.5).usedPercentText, "12.5%")
    }

    func testProviderResetWordingIsUsedVerbatimOnlyAsAFallbackWithNoInstant() {
        var r = reading(percent: 3)
        r.resetsAtText = "some shape the parser did not recognise"
        XCTAssertEqual(
            r.resetsText(now: Date(timeIntervalSince1970: 1_787_000_000)),
            "resets some shape the parser did not recognise"
        )
    }

    func testNoResetInformationYieldsNoResetClauseRatherThanAnInventedOne() {
        XCTAssertNil(reading(percent: 3).resetsText(now: Date()))
    }

    func testUnusedFiveHourWindowNeverFormatsAnUnknownResetAs1969() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = dateFrom("2026-12-08T12:00:00-06:00")
        for reset: Int? in [nil, 0] {
            var r = reading(percent: 0)
            r.window = .other(minutes: 300)
            r.resetsAtEpochS = reset
            XCTAssertEqual(DriverQuotaOutcome.reading(r).headline(checking: false), "0% used")
            XCTAssertNil(r.resetsText(now: now, calendar: calendar))
        }
    }

    /// Every driver normalises to `resetsAtEpochS` at the engine's parse
    /// boundary; this view formats every one of them identically. Within the
    /// coming week: weekday name and local time, never the zone name.
    func testResetInstantWithinTheComingWeekUsesWeekdayAndTime() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        // "now" is a Monday; the reset instant is that Friday at 4:04 PM.
        let now = dateFrom("2026-08-17T09:00:00-05:00")
        let resets = dateFrom("2026-08-21T16:04:00-05:00")
        var r = reading(percent: 3)
        r.resetsAtEpochS = Int(resets.timeIntervalSince1970)
        XCTAssertEqual(r.resetsText(now: now, calendar: calendar), "resets Friday 4:04 PM")
    }

    /// Beyond the coming week: a plain date, in one consistent style —
    /// never a raw ISO string and never sub-second precision.
    func testResetInstantBeyondTheComingWeekUsesAPlainDate() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = dateFrom("2026-08-01T09:00:00-05:00")
        let resets = dateFrom("2026-08-25T18:59:00-05:00")
        var r = reading(percent: 3)
        r.resetsAtEpochS = Int(resets.timeIntervalSince1970)
        XCTAssertEqual(r.resetsText(now: now, calendar: calendar), "resets Aug 25, 6:59 PM")
    }

    func testFriendlyResetDateBuckets() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let now = dateFrom("2026-12-14T09:00:00-06:00")
        let cases = [
            ("2026-12-14T10:55:00-06:00", "10:55 AM"),
            ("2026-12-15T14:00:00-06:00", "Tomorrow 2 PM"),
            ("2026-12-17T14:00:00-06:00", "Thursday 2 PM"),
            ("2026-12-21T14:00:00-06:00", "Dec 21, 2 PM"),
            ("2026-12-22T14:05:00-06:00", "Dec 22, 2:05 PM"),
            ("2026-12-28T14:00:00-06:00", "Dec 28, 2 PM"),
            ("2027-01-02T14:00:00-06:00", "Jan 2, 2027, 2 PM"),
            ("2026-12-13T14:00:00-06:00", "Yesterday 2 PM"),
        ]
        for (instant, expected) in cases {
            XCTAssertEqual(DriverQuotaReading.formattedResetInstant(dateFrom(instant),
                now: now, calendar: calendar), expected, instant)
        }
    }

    func testFriendlyDatesUseLocalCalendarAcrossMidnightAndDaylightSaving() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        // A 23-hour day still counts as tomorrow, and UTC dates are not local dates.
        XCTAssertEqual(DriverQuotaReading.formattedResetInstant(dateFrom("2026-03-09T04:30:00Z"),
            now: dateFrom("2026-03-07T23:30:00-06:00"), calendar: calendar), "Tomorrow 11:30 PM")
        XCTAssertEqual(DriverQuotaReading.formattedResetInstant(dateFrom("2027-01-01T14:00:00-06:00"),
            now: dateFrom("2026-12-31T09:00:00-06:00"), calendar: calendar), "Jan 1, 2027, 2 PM")
    }

    func testRowResetAndPauseUseTheSameFriendlyText() {
        let now = Date()
        let reset = Calendar.current.date(byAdding: .day, value: 3, to: now)!
        var r = reading(percent: 100)
        r.resetsAtEpochS = Int(reset.timeIntervalSince1970)
        let entry = DriverQuotaEntry(driver: "claude", observedAtEpochS: Int(now.timeIntervalSince1970), outcome: .reading(r))
        let dispatch = DriverDispatchStatus(
            driver: "claude", state: .quotaHeld,
            explanation: "Paused until \(DriverQuotaReading.formattedResetInstant(reset, now: now))",
            untilEpochS: Int(reset.timeIntervalSince1970))
        let row = DriverQuotaRow(entry: entry, now: now, checking: false, dispatch: dispatch)
        let friendly = DriverQuotaReading.formattedResetInstant(reset, now: now)
        XCTAssertEqual(row.statusText, "Paused until \(friendly)")
        XCTAssertEqual(row.detailLine(for: r), "resets \(friendly)")
        XCTAssertTrue(row.explanation.contains("until \(friendly)"))
        r.resetsAtEpochS = 0
        XCTAssertNil(row.detailLine(for: r))
        r.resetsAtEpochS = Int(now.timeIntervalSince1970) - 60
        XCTAssertTrue(row.detailLine(for: r)!.hasPrefix("reset "))
    }

    func testAbsoluteResetTooltipIncludesSecondsYearAndTimeZone() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "America/Chicago")!
        let epoch = Int(dateFrom("2026-12-17T14:05:37-06:00").timeIntervalSince1970)
        XCTAssertEqual(DriverQuotaReading.absoluteResetInstant(epoch, calendar: calendar),
            "Dec 17, 2026 at 2:05:37 PM GMT-06:00")
        XCTAssertNil(DriverQuotaReading.absoluteResetInstant(0, calendar: calendar))
        XCTAssertNil(DriverQuotaReading.absoluteResetInstant(nil, calendar: calendar))
    }

    func testDollarLimitLineShowsSpendPercentAndEstimatedMarker() {
        let now = Date(timeIntervalSince1970: 1_798_100_000)
        let budget = BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: 22_050_000,
            tokenUsage: DriverTokenUsage(totalTokens: 48_200_000, cachedTokens: 45_900_000, runsWithoutTokens: 2),
            state: .ok, held: false, resetsAtEpochS: 1_798_761_600)
        let spend = DriverSpendLimit(bedrock: budget)
        XCTAssertTrue(spend.line(now: now).contains("$22.05 est. of $200 (11%)"), spend.line(now: now))
        XCTAssertEqual(spend.percentText, "11%")
        XCTAssertTrue(spend.showsBar)
        XCTAssertEqual(spend.tokenLine, "48.2M tokens this month")
        XCTAssertEqual(spend.cachedDetail, "Cached reads: 45.9M (95% of tokens)")
        XCTAssertEqual(spend.missingTokenDataNote, "2 runs have no token data yet.")
        XCTAssertEqual(spend.state.label, "OK")

        let one = DriverSpendLimit(bedrock: BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: 0,
            tokenUsage: DriverTokenUsage(totalTokens: 0, cachedTokens: 0, runsWithoutTokens: 1),
            state: .ok, held: false, resetsAtEpochS: 1_798_761_600))
        XCTAssertEqual(one.missingTokenDataNote, "1 run has no token data yet.")

        let calendar = Calendar.current
        let nowDate = calendar.date(from: DateComponents(year: 2027, month: 1, day: 20, hour: 9))!
        let resetDate = calendar.date(from: DateComponents(year: 2027, month: 2, day: 1))!
        let exact = DriverSpendLimit(bedrock: BedrockMonthlyBudgetStatus(
            monthKey: "2027-01", limitUsd: 200, spentMicrousd: 22_050_000,
            state: .ok, held: false, resetsAtEpochS: Int(resetDate.timeIntervalSince1970)))
        XCTAssertEqual(exact.line(now: nowDate), "Monthly: $22.05 est. of $200 (11%), resets Feb 1")
    }

    func testDollarLimitZeroIsStoppedNotZeroPercent() {
        let budget = BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 0, spentMicrousd: 0,
            state: .limitReached, held: true, resetsAtEpochS: 1_798_761_600)
        let spend = DriverSpendLimit(bedrock: budget)
        XCTAssertTrue(spend.line(now: Date()).contains("of $0 (stopped)"), spend.line(now: Date()))
        XCTAssertFalse(spend.line(now: Date()).contains("0%)"))
        XCTAssertFalse(spend.showsBar)
        XCTAssertEqual(spend.state.label, "Limit reached")
    }

    func testDollarLimitOverLimitShowsRealAmountAndFullBar() {
        let budget = BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: 204_250_000,
            state: .limitReached, held: true, resetsAtEpochS: 1_798_761_600)
        let spend = DriverSpendLimit(bedrock: budget)
        XCTAssertEqual(spend.percentText, "102%")
        XCTAssertEqual(spend.barPercent, 100)
        XCTAssertTrue(spend.line(now: Date()).contains("$204.25 est. of $200 (102%)"))
    }

    func testUnreadableSpendSaysSoAndDrawsNoBar() {
        let budget = BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: nil,
            spendIncomplete: true,
            state: .unavailable, held: true, resetsAtEpochS: 1_798_761_600)
        let spend = DriverSpendLimit(bedrock: budget)
        XCTAssertTrue(spend.line(now: Date()).contains("Monthly: spend unavailable"), spend.line(now: Date()))
        XCTAssertFalse(spend.showsBar)
        XCTAssertEqual(spend.state.label, "Spend unavailable")

        let partial = DriverSpendLimit(bedrock: BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: 5_000_000,
            spendIncomplete: true,
            state: .unavailable, held: true, resetsAtEpochS: 1_798_761_600))
        XCTAssertFalse(partial.showsBar)
        XCTAssertTrue(partial.line(now: Date()).contains("at least $5.00 est."), partial.line(now: Date()))
    }

    func testOpenRouterEstimateMarkerOnlyWhenPartIsEstimated() {
        var budget = OpenRouterWeeklyBudgetStatus(
            limitUsd: 50, spentMicrousd: 5_060_000, state: .ok, resetsAtEpochS: 1_799_020_800)
        XCTAssertFalse(DriverSpendLimit(openrouter: budget).isEstimated)
        XCTAssertFalse(DriverSpendLimit(openrouter: budget).line(now: Date()).contains("est."))

        budget.estimatedMicrousd = 1
        XCTAssertTrue(DriverSpendLimit(openrouter: budget).isEstimated)
        XCTAssertTrue(DriverSpendLimit(openrouter: budget).line(now: Date()).contains("est."))
    }

    func testOverBudgetRowStillShowsACredentialsOrProviderHold() {
        let reason = "Bedrock monthly dollar limit reached ($204.25 / $200.00 estimate)."
        let budget = BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: 204_250_000,
            state: .limitReached, held: true, reason: reason, resetsAtEpochS: 1_798_761_600)
        let entry = DriverQuotaEntry(driver: "bedrock", observedAtEpochS: 0, outcome: .notTracked)
        func row(_ state: DriverDispatchState, _ explanation: String) -> DriverQuotaRow {
            DriverQuotaRow(
                entry: entry, now: Date(timeIntervalSince1970: 1_798_100_000), checking: false,
                dispatch: DriverDispatchStatus(driver: "bedrock", state: state, explanation: explanation),
                bedrockBudget: budget)
        }

        for (state, label) in [
            (DriverDispatchState.credentials, "Not signed in"),
            (.providerRefusal, "Paused by provider"),
            (.billingLimit, "Paused by provider"),
        ] {
            let held = row(state, "Something else holds dispatch.")
            XCTAssertEqual(held.statusText, label)
            XCTAssertTrue(held.statusIsHold)
            XCTAssertEqual(held.statusColor, .orange)
            XCTAssertTrue(held.accessibilityValue.contains("Something else holds dispatch."))
            XCTAssertTrue(held.accessibilityValue.contains("$204.25 est. of $200"))
        }

        // The engine's budget hold repeats the reason, even a spend tick behind.
        let budgetOnly = row(.billingLimit, reason.replacingOccurrences(of: "204.25", with: "203.10"))
        XCTAssertNil(budgetOnly.providerHold)
        XCTAssertEqual(budgetOnly.statusText, "Limit reached")
    }

    func testStoppedAndOkNeedTheEngineStateAndAReadableSpend() {
        func spend(limit: Int, spent: Int?) -> DriverSpendLimit {
            DriverSpendLimit(bedrock: BedrockMonthlyBudgetStatus(
                monthKey: "2026-12", limitUsd: limit, spentMicrousd: spent,
                state: .ok, held: false, resetsAtEpochS: 1_798_761_600))
        }
        XCTAssertFalse(spend(limit: 0, spent: 0).line(now: Date()).contains("stopped"))
        let unreadable = spend(limit: 200, spent: nil)
        XCTAssertEqual(unreadable.state.label, "Spend unavailable")
        XCTAssertFalse(unreadable.showsBar)
    }

    func testDollarLimitAccessibilityKeepsStatusTokensAndConcurrency() {
        let budget = BedrockMonthlyBudgetStatus(
            monthKey: "2026-12", limitUsd: 200, spentMicrousd: 22_050_000,
            tokenUsage: DriverTokenUsage(totalTokens: 48_200_000, cachedTokens: 45_900_000, runsWithoutTokens: 2),
            state: .ok, held: false, resetsAtEpochS: 1_798_761_600)
        let entry = DriverQuotaEntry(driver: "bedrock", observedAtEpochS: 1_000, outcome: .notTracked)
        let row = DriverQuotaRow(
            entry: entry,
            now: Date(timeIntervalSince1970: 1_000),
            checking: false,
            bedrockConcurrency: BedrockConcurrencyLimit(
                limit: 1, maxLimit: 1, occupancy: 1, adaptiveEnabled: true),
            bedrockBudget: budget)
        let value = row.accessibilityValue
        XCTAssertTrue(value.contains("OK"))
        XCTAssertTrue(value.contains("$22.05 est. of $200 (11%)"))
        XCTAssertTrue(value.contains("48.2M tokens this month"))
        XCTAssertTrue(value.contains("Cached reads: 45.9M (95% of tokens)"))
        XCTAssertTrue(value.contains("1 / 1 active"))
    }

    func testUnreadableCreditHeadroomIsNotShownAsAQuotaFigure() {
        let reading = DriverQuotaReading(
            usedPercent: 20, window: .weekly, source: "fixture",
            credits: DriverCreditState(claude: .init()))
        let entry = DriverQuotaEntry(driver: "claude", observedAtEpochS: 1_000, outcome: .reading(reading))
        let row = DriverQuotaRow(entry: entry, now: Date(timeIntervalSince1970: 1_000), checking: false)
        XCTAssertNil(row.creditSummary)
        XCTAssertFalse(row.accessibilityValue.contains("monthly headroom unknown"))
    }

    private func dateFrom(_ iso: String) -> Date {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]
        return formatter.date(from: iso)!
    }

    func testNonWeeklyWindowIsNeverLabelledThisWeek() {
        XCTAssertEqual(DriverQuotaWindow.weekly.label, "this week")
        XCTAssertNotEqual(DriverQuotaWindow.other(minutes: 300).label, "this week")
        XCTAssertEqual(DriverQuotaWindow.other(minutes: 0).label, "current period")
    }

    func testNeverCheckedSnapshotSaysSoRatherThanShowingAnEpochZeroTime() {
        let text = DriverQuotaSnapshot.empty.checkedText(now: Date(timeIntervalSince1970: 1_787_000_000))
        XCTAssertEqual(text, "Not checked yet")
    }

    func testCheckedTextReportsAge() {
        var snap = DriverQuotaSnapshot.empty
        snap.generatedAtEpochS = 1_787_000_000
        XCTAssertEqual(
            snap.checkedText(now: Date(timeIntervalSince1970: 1_787_000_600)),
            "Checked 10 min ago"
        )
    }

    func testRefreshAheadOfPaneClockShowsJustNow() {
        let snap = snapshot(["generated_at_epoch_s": 1_787_000_030])
        XCTAssertEqual(snap.footerText(now: Date(timeIntervalSince1970: 1_787_000_000)),
            "Checked just now")
        XCTAssertEqual(DriverQuotaSnapshot.ageText(seconds: -30), "just now")
    }

    func testDecodeReadsPendingDrivers() {
        let decoded = snapshot(["entries": [], "pending_drivers": ["claude", "grok"]])
        XCTAssertEqual(decoded.pendingDrivers, ["claude", "grok"])
        XCTAssertEqual(snapshot(["entries": []]).pendingDrivers, [])
    }

    @MainActor
    func testRefreshStateFollowsPendingDriversAsResultsArrive() {
        let model = ChatViewModel(socketPath: "/tmp/boss-quota-\(UUID().uuidString).sock")
        model.isRefreshingDriverQuota = true
        var snap = DriverQuotaSnapshot.empty
        snap.generatedAtEpochS = 1_787_000_000
        snap.pendingDrivers = ["agy", "claude", "codex", "grok"]
        model.applyEventForTest(.driverQuotaUsageResult(snapshot: snap))
        XCTAssertTrue(model.isRefreshingDriverQuota, "accepted refresh keeps the spinner")

        // One driver finishes while another is still pending.
        snap.pendingDrivers = ["claude"]
        model.applyEventForTest(.driverQuotaUsageResult(snapshot: snap))
        XCTAssertTrue(model.isRefreshingDriverQuota)
        XCTAssertFalse(model.driverQuota.pendingDrivers.contains("grok"))

        snap.pendingDrivers = []
        model.applyEventForTest(.driverQuotaUsageResult(snapshot: snap))
        XCTAssertFalse(model.isRefreshingDriverQuota, "cycle complete clears Refresh state")
    }

    @MainActor
    func testDeclinedRefreshEndsInFlightState() {
        let model = ChatViewModel(socketPath: "/tmp/boss-quota-\(UUID().uuidString).sock")
        model.isRefreshingDriverQuota = true
        var declined = DriverQuotaSnapshot.empty
        declined.generatedAtEpochS = 1_787_000_000
        declined.refreshThrottled = true
        model.applyEventForTest(.driverQuotaUsageResult(snapshot: declined))
        XCTAssertFalse(model.isRefreshingDriverQuota)
    }

    func testEveryFailureKindHasADistinguishableLabel() {
        let kinds: [DriverQuotaFailureKind] = [
            .notInstalled, .notAuthenticated, .probeFailed, .unparseable, .timeout,
        ]
        let labels = kinds.map(\.shortLabel)
        XCTAssertEqual(Set(labels).count, kinds.count, "failure kinds must not share a label")
        for label in labels {
            XCTAssertFalse(label.isEmpty)
            XCTAssertFalse(label.contains("0"), "a failure label must not read like a percentage")
            XCTAssertNotEqual(label, "—")
        }
    }

    // MARK: - Staleness

    /// A reading that has never been observed (`observedAtEpochS <= 0`) is
    /// never stale — there is nothing to measure age against.
    func testNeverObservedReadingIsNeverStale() {
        XCTAssertFalse(DriverQuotaRow.isStale(observedAtEpochS: 0, now: Date()))
        XCTAssertFalse(DriverQuotaRow.isStale(observedAtEpochS: -1, now: Date()))
    }

    /// Just under the threshold: not stale. Just over: stale. This is an
    /// absolute-age check against `now`, not a comparison against other rows
    /// — the engine stamps every entry in one snapshot with the same
    /// `observed_at_epoch_s`, so a roster-relative comparison could never
    /// fire in production.
    func testStalenessIsAnAbsoluteAgeCheckAgainstNow() {
        let now = Date(timeIntervalSince1970: 1_787_100_000)
        let threshold = DriverQuotaSection.staleThreshold
        let justUnder = Int(now.timeIntervalSince1970 - threshold + 1)
        let justOver = Int(now.timeIntervalSince1970 - threshold - 1)
        XCTAssertFalse(DriverQuotaRow.isStale(observedAtEpochS: justUnder, now: now))
        XCTAssertTrue(DriverQuotaRow.isStale(observedAtEpochS: justOver, now: now))
    }

    /// A reading well past the threshold (6h old against a 2h threshold) is
    /// stale even though it is the only entry — proving the check fires from
    /// absolute age alone, with nothing else in the roster to compare to.
    func testSixHourOldReadingIsStaleOnItsOwn() {
        let now = Date(timeIntervalSince1970: 1_787_100_000)
        let sixHoursAgo = Int(now.timeIntervalSince1970) - 6 * 60 * 60
        XCTAssertTrue(DriverQuotaRow.isStale(observedAtEpochS: sixHoursAgo, now: now))
    }

    /// The panel must not show provenance: a non-stale reading's detail line
    /// carries neither the removed "via <source>" segment nor the removed
    /// per-row "read just now" segment.
    func testDetailLineForAFreshReadingDropsProvenanceAndFreshnessSegments() {
        let now = Date(timeIntervalSince1970: 1_787_100_000)
        let entry = DriverQuotaEntry(
            driver: "claude",
            observedAtEpochS: Int(now.timeIntervalSince1970) - 30,
            outcome: .reading(reading(percent: 3))
        )
        let row = DriverQuotaRow(entry: entry, now: now, checking: false)
        let line = row.detailLine(for: reading(percent: 3)) ?? ""
        XCTAssertFalse(line.contains("via "), "provenance must not appear in the row: \(line)")
        XCTAssertFalse(line.contains("read "), "a fresh row must not carry a freshness note: \(line)")
    }

    /// OpenRouter has no provider quota probe and no dispatch status, so the
    /// quota row reads the weekly-limit hold from `openrouterBudget`.
    func testOpenRouterQuotaRowHoldsFromWeeklyBudgetWithoutDispatch() {
        let reset = 1_799_020_800
        let now = Date(timeIntervalSince1970: 1_798_100_000)
        let entry = DriverQuotaEntry(driver: "openrouter", observedAtEpochS: 0, outcome: .notTracked)
        func budget(_ state: OpenRouterBudgetState, reason: String?) -> OpenRouterWeeklyBudgetStatus {
            OpenRouterWeeklyBudgetStatus(
                limitUsd: 10, spentMicrousd: 10_400_000, state: state,
                reason: reason, resetsAtEpochS: reset)
        }

        let held = DriverQuotaRow(
            entry: entry, now: now, checking: false,
            openrouterBudget: budget(
                .limitReached,
                reason: "OpenRouter weekly dollar limit reached; resets 2027-01-04T00:00:00Z."))
        XCTAssertEqual(held.statusText, "Limit reached")
        XCTAssertTrue(held.statusIsHold)
        XCTAssertEqual(held.pauseUntil, reset)
        XCTAssertFalse(held.explanationProse.text.contains("2027-01-04T00:00:00Z"), held.explanationProse.text)
        XCTAssertTrue(held.accessibilityValue.contains("Limit reached"))

        let limitZero = DriverQuotaRow(
            entry: entry, now: now, checking: false,
            openrouterBudget: OpenRouterWeeklyBudgetStatus(
                limitUsd: 0, spentMicrousd: 0, state: .limitReached,
                reason: "OpenRouter weekly dollar limit is $0.00.", resetsAtEpochS: reset))
        XCTAssertEqual(limitZero.statusText, "Limit reached")
        XCTAssertTrue(limitZero.statusIsHold)
        XCTAssertNil(limitZero.pauseUntil)

        let unavailable = DriverQuotaRow(
            entry: entry, now: now, checking: false,
            openrouterBudget: budget(
                .unavailable,
                reason: "Cannot establish OpenRouter weekly spend. Failing closed."))
        XCTAssertEqual(unavailable.statusText, "Spend unavailable")
        XCTAssertTrue(unavailable.statusIsHold)
        XCTAssertNil(unavailable.pauseUntil)
        XCTAssertEqual(unavailable.explanation, "Cannot establish OpenRouter weekly spend. Failing closed.")

        let idle = DriverQuotaRow(
            entry: entry, now: now, checking: false,
            openrouterBudget: budget(.ok, reason: nil))
        XCTAssertEqual(idle.statusText, "OK")
        XCTAssertFalse(idle.statusIsHold)
        XCTAssertEqual(idle.explanation, "No worker cap is currently applied. Provider limits and routing rules still apply.")
    }

    /// Bedrock has no quota to report, so its live cap stands in for the
    /// "Workers unknown" an unpaced row would otherwise show.
    func testUntrackedBedrockRowReportsItsConcurrencyCap() {
        let entry = DriverQuotaEntry(driver: "bedrock", observedAtEpochS: 1000, outcome: .notTracked)
        let row = DriverQuotaRow(
            entry: entry,
            now: Date(timeIntervalSince1970: 1_000),
            checking: false,
            bedrockConcurrency: BedrockConcurrencyLimit(
                limit: 1, maxLimit: 1, occupancy: 1, adaptiveEnabled: true
            )
        )
        XCTAssertFalse(row.showsWorkersText)
        XCTAssertEqual(
            row.accessibilityValue,
            "No spend data; 1 / 1 active — overflow routed to eligible drivers"
        )
        XCTAssertTrue(DriverQuotaRow(entry: entry, now: Date(), checking: false).showsWorkersText)
    }

    /// A genuinely stale reading (past the threshold) does get the "read …"
    /// freshness note — the one case the indicator exists for.
    func testDetailLineForAStaleReadingIncludesAFreshnessNote() {
        let now = Date(timeIntervalSince1970: 1_787_100_000)
        let sixHoursAgo = Int(now.timeIntervalSince1970) - 6 * 60 * 60
        let entry = DriverQuotaEntry(
            driver: "codex",
            observedAtEpochS: sixHoursAgo,
            outcome: .reading(reading(percent: 3))
        )
        let row = DriverQuotaRow(entry: entry, now: now, checking: false)
        let line = row.detailLine(for: reading(percent: 3)) ?? ""
        XCTAssertTrue(line.contains("read "), "a stale row must carry a freshness note: \(line)")
    }

    func testDecodesPacingStatusAndModelGroupsAndOverrideModes() {
        let routing = DriverEffectiveRouting.decode(from: [
            "effective": ["grok": 0, "claude": 60, "codex": 40, "agy": 0],
            "exclusions": ["agy paced: cap 0"],
            "all_unavailable": false,
            "pacing": [
                [
                    "driver": "agy",
                    "cap": 1,
                    "active_workers": 1,
                    "override_mode": ["mode": "auto"],
                    "reason": "Claude / GPT-OSS: 8.0% left over 30m (8.15%/worker-h prior -> cap 1)",
                    "measured_runs": 4,
                    "tokens_per_worker_hour": 28_780,
                    "requests_per_worker_hour_tenths": 30,
                    "groups": [
                        [
                            "id": "claude-5h",
                            "label": "5h",
                            "model_group": "Claude / GPT-OSS",
                            "window_minutes": 300,
                            "remaining_bps": 800,
                            "remaining_secs": 1800,
                            "active_workers": 1,
                            "cap": 1,
                            "burn_bps_per_worker_hour": 815,
                            "reason": "8.0% left over 30m -> cap 1",
                        ],
                    ],
                ],
                [
                    "driver": "claude",
                    "cap": 4,
                    "active_workers": 2,
                    "override_mode": ["mode": "cap", "max_workers": 4],
                    "reason": "Concurrency capped at 4 workers by override",
                    "measured_runs": 15,
                    "tokens_per_worker_hour": 325_201,
                    "requests_per_worker_hour_tenths": 133,
                ],
            ],
        ])
        XCTAssertEqual(routing.pacing.count, 2)
        let agy = routing.pacing[0]
        XCTAssertEqual(agy.capBadgeText, "Cap 1 · 1 active")
        XCTAssertTrue(agy.isAtOrOverCap)
        XCTAssertEqual(agy.groups.count, 1)
        XCTAssertEqual(agy.groups[0].summaryLine, "Claude / GPT-OSS: cap 1 · 1 active")
        XCTAssertEqual(agy.measuredHistoryLine, "Run history (4 runs): 29k tok/worker-h · 3.0 req/worker-h")

        let claude = routing.pacing[1]
        XCTAssertEqual(claude.overrideMode, .cap(maxWorkers: 4))
        XCTAssertEqual(claude.capBadgeText, "Cap 4 · 2 active (override)")
        XCTAssertFalse(claude.isAtOrOverCap)
        XCTAssertEqual(claude.measuredHistoryLine, "Run history (15 runs): 325k tok/worker-h · 13.3 req/worker-h")

        var fallbackSnap = DriverQuotaSnapshot.empty
        fallbackSnap.pacing = [DriverPacingStatus(driver: "codex", cap: nil, activeWorkers: 0, overrideMode: .disabled, reason: "Disabled")]
        XCTAssertEqual(
            DriverQuotaSection.resolvedPacing(driver: "claude", routing: routing, quota: fallbackSnap)?.cap,
            4
        )
        XCTAssertEqual(
            DriverQuotaSection.resolvedPacing(driver: "codex", routing: routing, quota: fallbackSnap)?.capBadgeText,
            "Uncapped · 0 active (override)"
        )
        XCTAssertEqual(DriverPacingOverride.cap(maxWorkers: 6).wireDictionary["max_workers"] as? Int, 6)
        XCTAssertEqual(DriverPacingOverride.disabled.wireDictionary["mode"] as? String, "disabled")
        XCTAssertEqual(DriverPacingOverride.auto.wireDictionary["mode"] as? String, "auto")
    }

    @MainActor
    func testFullRowDisclosureTogglesAllLimitsDetailsAndNestedCalculation() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let now = Date(timeIntervalSince1970: 1000)
            let snapshot = BossDriverQuotaCapture.snapshot(now: 1000)
            var agyEntry = try XCTUnwrap(snapshot.entries.first { $0.driver == "agy" })
            if case .reading(var reading) = agyEntry.outcome {
                reading.windows.append(DriverQuotaLimit(
                    id: "gemini-1d", label: "Daily", modelGroup: "Gemini Models",
                    reading: DriverQuotaReading(
                        usedPercent: 10, window: .other(minutes: 1440),
                        resetsAtEpochS: nil, resetsAtText: nil, source: "test"
                    )
                ))
                agyEntry = DriverQuotaEntry(
                    driver: agyEntry.driver, observedAtEpochS: agyEntry.observedAtEpochS,
                    outcome: .reading(reading)
                )
            }
            let agyPacing = try XCTUnwrap(snapshot.pacing.first { $0.driver == "agy" })

            let host = NSHostingView(rootView:
                Form {
                    DriverQuotaRow(entry: agyEntry, now: now, checking: false, pacing: agyPacing)
                }
                .formStyle(.grouped)
                .frame(width: 600, height: 600)
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 600, height: 600),
                styleMask: [.borderless], backing: .buffered, defer: false
            )
            window.contentView = host
            host.frame = NSRect(x: 0, y: 0, width: 600, height: 600)

            @MainActor
            func settle() {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.05))
                host.layoutSubtreeIfNeeded()
                if let bitmap = host.bitmapImageRepForCachingDisplay(in: host.bounds) {
                    host.cacheDisplay(in: host.bounds, to: bitmap)
                }
            }

            @MainActor
            func findDisclosure(labeled target: String, in root: Any) -> NSObject? {
                AccessibilityTestHelpers.findFirst(in: root) { node in
                    let role = AccessibilityTestHelpers.role(of: node)
                    guard role == NSAccessibility.Role.button.rawValue
                        || role == NSAccessibility.Role.disclosureTriangle.rawValue else { return false }
                    return AccessibilityTestHelpers.label(of: node) == target
                }
            }

            @MainActor
            func isExpanded(_ node: NSObject) -> Bool {
                let value = AccessibilityTestHelpers.value(of: node)
                if let number = value as? NSNumber { return number.boolValue }
                if let text = value as? String { return text == "expanded" }
                return false
            }

            @MainActor
            func containsStaticText(_ needle: String, in root: Any) -> Bool {
                AccessibilityTestHelpers.findFirst(in: root) { node in
                    (AccessibilityTestHelpers.value(of: node) as? String)?.contains(needle) == true
                        || AccessibilityTestHelpers.label(of: node)?.contains(needle) == true
                } != nil
            }

            settle()

            let allLimits = try XCTUnwrap(
                findDisclosure(labeled: "All limits", in: host),
                "All limits disclosure row should be exposed"
            )
            XCTAssertFalse(isExpanded(allLimits))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(allLimits))
            settle()
            let allLimitsExpanded = try XCTUnwrap(findDisclosure(labeled: "All limits", in: host))
            XCTAssertTrue(isExpanded(allLimitsExpanded))
            XCTAssertTrue(AccessibilityTestHelpers.performPress(allLimitsExpanded))
            settle()
            let allLimitsCollapsed = try XCTUnwrap(findDisclosure(labeled: "All limits", in: host))
            XCTAssertFalse(isExpanded(allLimitsCollapsed))

            let details = try XCTUnwrap(
                findDisclosure(labeled: "Details", in: host),
                "Details disclosure row should be exposed"
            )
            XCTAssertFalse(isExpanded(details))
            XCTAssertNil(
                findDisclosure(labeled: "Calculation", in: host),
                "Nested Calculation disclosure should not exist while Details is collapsed"
            )

            XCTAssertTrue(AccessibilityTestHelpers.performPress(details))
            settle()
            let detailsExpanded = try XCTUnwrap(findDisclosure(labeled: "Details", in: host))
            XCTAssertTrue(isExpanded(detailsExpanded))

            let calculation = try XCTUnwrap(
                findDisclosure(labeled: "Calculation", in: host),
                "Nested Calculation disclosure should appear inside Details"
            )
            XCTAssertFalse(isExpanded(calculation))
            XCTAssertFalse(
                containsStaticText(agyPacing.reason, in: host),
                "Calculation details should stay hidden while Calculation is collapsed"
            )
            XCTAssertTrue(AccessibilityTestHelpers.performPress(calculation))
            settle()
            let calculationExpanded = try XCTUnwrap(findDisclosure(labeled: "Calculation", in: host))
            XCTAssertTrue(isExpanded(calculationExpanded))
            XCTAssertTrue(
                containsStaticText(agyPacing.reason, in: host),
                "Calculation details should appear after pressing Calculation"
            )
            XCTAssertTrue(AccessibilityTestHelpers.performPress(calculationExpanded))
            settle()
            let calculationCollapsed = try XCTUnwrap(findDisclosure(labeled: "Calculation", in: host))
            XCTAssertFalse(isExpanded(calculationCollapsed))
            XCTAssertFalse(
                containsStaticText(agyPacing.reason, in: host),
                "Calculation details should disappear after collapsing Calculation"
            )

            XCTAssertTrue(AccessibilityTestHelpers.performPress(detailsExpanded))
            settle()
            let detailsCollapsed = try XCTUnwrap(findDisclosure(labeled: "Details", in: host))
            XCTAssertFalse(isExpanded(detailsCollapsed))
            XCTAssertNil(
                findDisclosure(labeled: "Calculation", in: host),
                "Nested Calculation disclosure should disappear when Details collapses"
            )
        }
    }

    @MainActor
    func testWeeklyLimitsAlwaysInlineAndEmptyDisclosureRemoved() {
        let now = Date(timeIntervalSince1970: 1000)
        let snapshot = BossDriverQuotaCapture.snapshot(now: 1000)
        // agy has gemini-5h (100% -> headline) and gemini-weekly (26.3%).
        let agyRow = DriverQuotaRow(entry: snapshot.entries[0], now: now, checking: false, pacing: snapshot.pacing[0])
        XCTAssertEqual(agyRow.summaryWindow?.id, "gemini-5h")
        XCTAssertEqual(agyRow.inlineWeeklyWindows.map(\.id), ["gemini-weekly"])
        XCTAssertTrue(agyRow.disclosureWindows.isEmpty)

        // When weekly is the headline, it is not duplicated in inlineWeeklyWindows and non-weekly stays in disclosure.
        guard case .reading(var agyReading) = snapshot.entries[0].outcome else { return XCTFail("reading") }
        agyReading.windows[0].reading.usedPercent = 100
        agyReading.windows[1].reading.usedPercent = 20
        agyReading.windows[1].reading.resetsAtEpochS = 1500
        let weeklyHeadlineEntry = DriverQuotaEntry(driver: "agy", observedAtEpochS: 1000, outcome: .reading(agyReading))
        let weeklyHeadlineRow = DriverQuotaRow(entry: weeklyHeadlineEntry, now: now, checking: false)
        XCTAssertEqual(weeklyHeadlineRow.summaryWindow?.id, "gemini-weekly")
        XCTAssertTrue(weeklyHeadlineRow.inlineWeeklyWindows.isEmpty)
        XCTAssertEqual(weeklyHeadlineRow.disclosureWindows.map(\.id), ["gemini-5h"])

        // When a third non-weekly window exists, it stays in disclosure while weekly is inline.
        var threeWindowReading = agyReading
        threeWindowReading.windows[0].reading.usedPercent = 26.3
        threeWindowReading.windows[1].reading.usedPercent = 100
        threeWindowReading.windows.append(DriverQuotaLimit(
            id: "gemini-1d", label: "Daily", modelGroup: "Gemini Models",
            reading: DriverQuotaReading(usedPercent: 10, window: .other(minutes: 1440), resetsAtEpochS: nil, resetsAtText: nil, source: "test")
        ))
        let threeWindowRow = DriverQuotaRow(
            entry: DriverQuotaEntry(driver: "agy", observedAtEpochS: 1000, outcome: .reading(threeWindowReading)),
            now: now, checking: false
        )
        XCTAssertEqual(threeWindowRow.summaryWindow?.id, "gemini-5h")
        XCTAssertEqual(threeWindowRow.inlineWeeklyWindows.map(\.id), ["gemini-weekly"])
        XCTAssertEqual(threeWindowRow.disclosureWindows.map(\.id), ["gemini-1d"])
    }

    private func reading(percent: Double) -> DriverQuotaReading {
        DriverQuotaReading(
            usedPercent: percent,
            window: .weekly,
            resetsAtEpochS: nil,
            resetsAtText: nil,
            source: "test"
        )
    }
}

// Credit parsing uses monetary cents, independently of plan percentages.
final class ClaudeUsageCreditsTests: XCTestCase {
    func testCreditStatesRetainPlanUsageAndShowHeadroom() {
        for (enabled, payable, cents, expected) in [
            (true, true, 221005, "enabled"), (true, false, 0, "exhausted"),
            (false, false, 0, "disabled"),
        ] {
            let outcome = DriverQuotaOutcome.decode(["state": "reading", "used_percent": 100,
                "window": ["kind": "weekly"], "source": "fixture",
                "credits": ["enabled": enabled, "claude": ["payable": payable, "remaining_usd_cents": cents]]])
            guard case .reading(let reading) = outcome else { return XCTFail("reading expected") }
            XCTAssertEqual(reading.usedPercent, 100)
            XCTAssertTrue(reading.credits?.summary.contains(expected) == true)
            XCTAssertEqual(reading.credits?.claude?.remainingUSDCents, UInt64(cents))
        }
        let unknown = DriverCreditState.decode(["claude": [:]])
        XCTAssertTrue(unknown?.summary.contains("unreadable") == true)
        XCTAssertNil(DriverCreditState.decode(nil))
    }
}

extension ClaudeUsageCreditsTests {
    func testCreditAnnotationExpiresAndRollbackRestoresPlanPause() {
        let now = Date(timeIntervalSince1970: 2000)
        var reading = DriverQuotaReading(usedPercent: 100, window: .weekly,
            resetsAtEpochS: 10000, source: "fixture", displayOnlyReason: "Running on usage credits",
            credits: DriverCreditState(enabled: true, claude: .init(remainingUSDCents: 221005, payable: true)))
        XCTAssertNil(reading.bindingWindow(now: now, observedAtEpochS: 1990))
        XCTAssertNotNil(reading.bindingWindow(now: now, observedAtEpochS: 174))
        XCTAssertNil(reading.bindingWindow(now: now, observedAtEpochS: 175))
        reading.displayOnlyReason = nil
        XCTAssertNotNil(reading.bindingWindow(now: now, observedAtEpochS: 1990))
    }
}
