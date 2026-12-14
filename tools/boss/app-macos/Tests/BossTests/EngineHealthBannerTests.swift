import XCTest
@testable import Boss

/// Covers the ChatViewModel dispatch arm that turns a raw
/// `engine_health_result` payload into the `engineHealthIssues` /
/// `engineAnthropicApiKeyPresent` state that the top-of-window
/// `EngineHealthBanner` and the Settings-pane warning bind to.
/// Introduced after #699 where a missing `ANTHROPIC_API_KEY` silently
/// broke summarization with no UI affordance — the banner is the UI
/// affordance, so its source of truth must be tested.
@MainActor
final class EngineHealthBannerTests: XCTestCase {

    func testTmuxCrashWarningRendersEngineTextAndClearsAfterUpgrade() {
        let model = makeModel()
        let warning = EngineHealthIssue(
            kind: "tmux_focus_out_crash", severity: "warning",
            title: "tmux may crash every session — upgrade to 3.8 or newer",
            body: "Installed tmux (tmux 3.6a) has a known crash that can kill every session at once. Upgrade with `brew upgrade tmux`."
        )
        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [warning]))
        XCTAssertEqual(model.bannerHealthIssues, [warning])
        XCTAssertEqual(EngineHealthBanner.headline(for: model.bannerHealthIssues), warning.title)
        XCTAssertTrue(EngineHealthBanner.accessibilityLabel(for: model.bannerHealthIssues).contains(warning.body))
        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: []))
        XCTAssertTrue(model.bannerHealthIssues.isEmpty)
    }

    /// The healthy case: engine reports the key is present with no
    /// issues. The banner-driving array must end up empty and the
    /// presence bit must flip to `true`.
    func testHealthyEngineLeavesIssueListEmpty() {
        let model = makeModel()

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: []
        ))

        XCTAssertTrue(model.engineAnthropicApiKeyPresent)
        XCTAssertTrue(model.engineHealthIssues.isEmpty)
    }

    /// The chore's headline case: engine reports the key is missing
    /// and returns the `missing_anthropic_api_key` issue. The banner's
    /// source of truth must be populated so the chrome strip renders.
    func testMissingApiKeySurfacesIssueAndClearsPresenceBit() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: "missing_anthropic_api_key",
            severity: "warning",
            title: "ANTHROPIC_API_KEY is not set",
            body: "Live worker summaries are disabled. Set the env var and relaunch Boss."
        )

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: false,
            issues: [issue]
        ))

        XCTAssertFalse(model.engineAnthropicApiKeyPresent)
        XCTAssertEqual(model.engineHealthIssues, [issue])
    }

    /// Engine reports dispatch is paused — the `dispatch_paused` warning
    /// issue must surface in `engineHealthIssues` so the amber banner
    /// renders. The issue body contains the `bossctl dispatch resume`
    /// remediation so operators know how to unblock dispatch.
    func testDispatchPausedSurfacesWarningIssue() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: "dispatch_paused",
            severity: "warning",
            title: "Dispatch is globally paused",
            body: "Run `bossctl dispatch resume` to restore normal dispatch."
        )

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [issue]
        ))

        XCTAssertTrue(model.engineAnthropicApiKeyPresent)
        XCTAssertEqual(model.engineHealthIssues, [issue])
    }

    /// Engine reports GitHub traffic is paused — the `github_traffic_paused`
    /// warning must surface in `bannerHealthIssues` so the amber banner
    /// and Resume GitHub button render.
    func testGitHubTrafficPausedSurfacesWarningIssue() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: "github_traffic_paused",
            severity: "warning",
            title: "GitHub traffic is paused — engine GitHub API calls are stopped",
            body: "Click Resume GitHub, run `bossctl github resume`, or re-enable `github_api_traffic` in Feature Flags."
        )

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [issue]
        ))

        XCTAssertEqual(model.bannerHealthIssues, [issue])
        XCTAssertEqual(EngineHealthBanner.headline(for: model.bannerHealthIssues), issue.title)
        XCTAssertTrue(EngineHealthBanner.accessibilityLabel(for: model.bannerHealthIssues).contains(issue.body))
    }

    /// Resume GitHub unsets `github_api_traffic` (same as `bossctl github resume`)
    /// and re-polls engine health so the banner can clear.
    func testResumeGitHubTrafficUnsetsTheFlagAndRepollsHealth() {
        let model = makeModel()
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }

        model.resumeGitHubTraffic()

        XCTAssertEqual(sent.count, 2)
        XCTAssertEqual(sent[0]["type"] as? String, "unset_feature_flag")
        XCTAssertEqual(sent[0]["name"] as? String, "github_api_traffic")
        XCTAssertNil(sent[0]["enabled"])
        XCTAssertEqual(sent[1]["type"] as? String, "get_engine_health")
    }

    /// A resume (healthy report with no dispatch_paused issue) must
    /// clear the banner. Without this, the amber strip persists after
    /// `bossctl dispatch resume` runs — defeating the reactivity the
    /// polling mechanism provides.
    func testDispatchResumedClearsPausedIssue() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: "dispatch_paused",
            severity: "warning",
            title: "Dispatch is globally paused",
            body: "Run `bossctl dispatch resume` to restore normal dispatch."
        )
        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [issue]
        ))
        XCTAssertFalse(model.engineHealthIssues.isEmpty)

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: []
        ))

        XCTAssertTrue(model.engineHealthIssues.isEmpty)
    }

    /// `automation_paused` is still recorded from the health report
    /// (engine stays authoritative; `bossctl` and Settings still see
    /// it) but it is not a banner kind — the toolbar toggle is the
    /// presentation surface.
    func testAutomationPausedIsRecordedButExcludedFromBannerIssues() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: EngineHealthIssue.automationPausedKind,
            severity: "warning",
            title: "Automations paused",
            body: "Run `bossctl automation resume` to restore."
        )

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [issue]
        ))

        XCTAssertTrue(model.isAutomationPaused)
        XCTAssertEqual(model.engineHealthIssues, [issue])
        XCTAssertTrue(model.bannerHealthIssues.isEmpty)
    }

    /// A sibling `dispatch_paused` issue still belongs in the banner
    /// when automations are also paused. Filtering must be kind-specific,
    /// not a blanket "drop every pause".
    func testDispatchPausedRemainsABannerIssueAlongsideAutomationPaused() {
        let model = makeModel()
        let automation = EngineHealthIssue(
            kind: EngineHealthIssue.automationPausedKind,
            severity: "warning",
            title: "Automations paused",
            body: "…"
        )
        let dispatch = EngineHealthIssue(
            kind: "dispatch_paused",
            severity: "warning",
            title: "Dispatch is globally paused",
            body: "Run `bossctl dispatch resume` to restore normal dispatch."
        )

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [automation, dispatch]
        ))

        XCTAssertTrue(model.isAutomationPaused)
        XCTAssertEqual(model.bannerHealthIssues, [dispatch])
    }

    /// An external resume (`bossctl automation resume`, or another
    /// client) arrives as a health report without the issue. The
    /// toolbar must flip without a local flag to clear.
    func testAutomationResumedClearsPausedFlagFromHealthReport() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: EngineHealthIssue.automationPausedKind,
            severity: "warning",
            title: "Automations paused",
            body: "…"
        )
        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [issue]
        ))
        XCTAssertTrue(model.isAutomationPaused)

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: []
        ))

        XCTAssertFalse(model.isAutomationPaused)
        XCTAssertTrue(model.bannerHealthIssues.isEmpty)
    }

    /// Clicking the toolbar control while automations are running must
    /// send `set_automation_paused` with the fixed toolbar reason, and
    /// must not flip `engineHealthIssues` itself.
    func testToggleWhileRunningSendsPauseRPCWithoutLocalFlip() {
        let model = makeModel()
        let recorder = PayloadRecorder()
        model.outboundRecorder = { payload in recorder.value.append(payload) }

        XCTAssertFalse(model.isAutomationPaused)
        model.toggleAutomationPaused()

        XCTAssertFalse(model.isAutomationPaused, "engine remains the source of truth until the next health report")
        let pause = recorder.value.first { $0["type"] as? String == "set_automation_paused" }
        XCTAssertEqual(pause?["paused"] as? Bool, true)
        XCTAssertEqual(pause?["reason"] as? String, AutomationPauseControl.toolbarReason)
        XCTAssertTrue(
            recorder.value.contains { $0["type"] as? String == "get_engine_health" },
            "must re-poll health so a late broadcast is not the only refresh path"
        )
    }

    /// Clicking the toolbar control while automations are paused must
    /// send `set_automation_paused { paused: false }` with no reason.
    func testToggleWhilePausedSendsResumeRPC() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: EngineHealthIssue.automationPausedKind,
            severity: "warning",
            title: "Automations paused",
            body: "…"
        )
        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [issue]
        ))
        let recorder = PayloadRecorder()
        model.outboundRecorder = { payload in recorder.value.append(payload) }

        model.toggleAutomationPaused()

        XCTAssertTrue(model.isAutomationPaused, "resume does not clear local state until the engine reports it")
        let resume = recorder.value.first { $0["type"] as? String == "set_automation_paused" }
        XCTAssertEqual(resume?["paused"] as? Bool, false)
        XCTAssertNil(resume?["reason"])
    }

    /// The two toolbar treatments must differ by caption, glyph, and
    /// engaged vs quiet fill — paused must be distinguishable from
    /// running without hovering.
    func testPausedToolbarTreatmentIsVisuallyDistinctFromRunning() {
        XCTAssertNotEqual(
            AutomationPauseControl.caption(isPaused: true),
            AutomationPauseControl.caption(isPaused: false)
        )
        XCTAssertNotEqual(
            AutomationPauseControl.symbolName(isPaused: true),
            AutomationPauseControl.symbolName(isPaused: false)
        )
        XCTAssertTrue(AutomationPauseControl.usesEngagedTreatment(isPaused: true))
        XCTAssertFalse(AutomationPauseControl.usesEngagedTreatment(isPaused: false))
    }

    /// A subsequent healthy report must clear a previously-surfaced
    /// issue. Otherwise the banner would stick around after the user
    /// restarted Boss with the env var set — exactly the affordance
    /// the chore wants to be reactive.
    func testHealthyReportClearsPreviouslySurfacedIssue() {
        let model = makeModel()
        let issue = EngineHealthIssue(
            kind: "missing_anthropic_api_key",
            severity: "warning",
            title: "ANTHROPIC_API_KEY is not set",
            body: "..."
        )
        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: false,
            issues: [issue]
        ))
        XCTAssertFalse(model.engineHealthIssues.isEmpty)

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: []
        ))

        XCTAssertTrue(model.engineAnthropicApiKeyPresent)
        XCTAssertTrue(model.engineHealthIssues.isEmpty)
    }

    /// A pre-start spawn-failure streak alert is engine-written text: the
    /// banner must show the engine's title as its headline and the engine's
    /// body (with the full latest error) when expanded, unchanged. The app
    /// infers nothing — it has no idea what a "streak" is.
    func testSpawnFailureStreakAlertRendersEngineProvidedText() {
        let model = makeModel()
        let alert = Self.streakIssue(
            title: "codex review-guide workers are failing to start: 28 consecutive failures, "
                + "none succeeded (first 1 day ago)",
            body: "Latest error (2 minutes ago, execution exec_guide_28):\n"
                + "codex hook-trust gate refused the spawn: hooks/list returned no hook entries"
        )

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [alert]))

        XCTAssertEqual(model.bannerHealthIssues, [alert], "the alert must be a banner issue")
        XCTAssertEqual(EngineHealthBanner.headline(for: model.bannerHealthIssues), alert.title)
        let expanded = EngineHealthBanner.accessibilityLabel(for: model.bannerHealthIssues)
        XCTAssertTrue(expanded.contains(alert.title))
        XCTAssertTrue(expanded.contains(alert.body), "the full latest error must be shown verbatim")
    }

    /// The engine lists the streak alert first, so it — not a lower-priority
    /// warning sharing the banner — is the collapsed headline.
    func testSpawnFailureStreakAlertIsTheHeadlineAheadOfOtherIssues() {
        let model = makeModel()
        let alert = Self.streakIssue(
            title: "codex review-guide workers are failing to start: 2 consecutive failures, "
                + "none succeeded (first 9 minutes ago)",
            body: "Latest error (just now, execution exec_guide_2):\nrefused"
        )
        let paused = EngineHealthIssue(
            kind: "dispatch_paused",
            severity: "warning",
            title: "Dispatch is globally paused",
            body: "Run `bossctl dispatch resume` to restore normal dispatch."
        )

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [alert, paused]))

        XCTAssertEqual(
            EngineHealthBanner.headline(for: model.bannerHealthIssues),
            "\(alert.title) (1 more)"
        )
    }

    /// An in-place update (the next failure) replaces the banner text with
    /// the engine's new count, and the resolving report clears it.
    func testSpawnFailureStreakAlertUpdatesInPlaceAndClears() {
        let model = makeModel()
        let second = Self.streakIssue(title: "codex review-guide: 2 consecutive failures", body: "refusal 2")
        let third = Self.streakIssue(title: "codex review-guide: 3 consecutive failures", body: "refusal 3")

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [second]))
        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [third]))
        XCTAssertEqual(model.bannerHealthIssues, [third], "one alert, carrying the latest count and error")
        XCTAssertEqual(EngineHealthBanner.headline(for: model.bannerHealthIssues), third.title)

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: []))
        XCTAssertTrue(model.bannerHealthIssues.isEmpty)
    }

    /// Two combinations can alert at once and share a `kind`; both must
    /// survive into the banner's issue list as distinct entries.
    func testTwoSpawnFailureStreakAlertsBothReachTheBanner() {
        let model = makeModel()
        let guide = Self.streakIssue(title: "codex review-guide: 4 consecutive failures", body: "guide refusal")
        let standard = Self.streakIssue(title: "codex standard: 2 consecutive failures", body: "standard refusal")

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [guide, standard]))

        XCTAssertEqual(model.bannerHealthIssues, [guide, standard])
        let expanded = EngineHealthBanner.accessibilityLabel(for: model.bannerHealthIssues)
        XCTAssertTrue(expanded.contains("guide refusal"))
        XCTAssertTrue(expanded.contains("standard refusal"))
    }

    func testEngineConditionsDecodeAppearAndExpireWithHealthReport() {
        let raw: [String: Any] = [
            "kind": "ci_infrastructure_failure",
            "scope": ["kind": "host", "target": "rascal"],
            "since_epoch_s": 1_796_590_000,
            "last_seen_epoch_s": 1_796_590_300,
            "evidence": "disk full (disk_full) across 2 open PR(s); latest log: No space left on device",
            "recommended_handling": "Retry or wait for the Buildkite job retry — do not escalate.",
        ]
        guard let decoded = EngineCondition.decode(raw) else {
            return XCTFail("expected EngineCondition to decode")
        }
        XCTAssertEqual(decoded.kindTitle, "CI Infrastructure Failure")
        XCTAssertEqual(decoded.scopeBadge, "host:rascal")
        XCTAssertTrue(decoded.isErrorSeverity)

        let model = makeModel()
        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [],
            conditions: [decoded]
        ))
        XCTAssertEqual(model.engineConditions, [decoded])

        let timing = CurrentConditionsSection.timingPhrase(
            for: decoded,
            now: Date(timeIntervalSince1970: 1_796_590_600)
        )
        XCTAssertTrue(timing.contains("since"), timing)
        XCTAssertTrue(timing.contains("last seen"), timing)

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [], conditions: []))
        XCTAssertTrue(model.engineConditions.isEmpty)
    }

    /// A Bedrock throttling storm is a warning, never an error banner or modal:
    /// it appears in the conditions list and expires with the health report.
    func testDriverThrottlingStormConditionIsAWarningThatExpires() {
        let raw: [String: Any] = [
            "kind": "driver_throttling_storm",
            "scope": ["kind": "driver", "target": "bedrock"],
            "since_epoch_s": 1_796_590_000,
            "last_seen_epoch_s": 1_796_590_090,
            "evidence": "a request hit 6 consecutive HTTP 429s; 2 Bedrock run(s) live",
            "recommended_handling": "Let retries run; Boss has not changed concurrency.",
        ]
        guard let decoded = EngineCondition.decode(raw) else {
            return XCTFail("expected EngineCondition to decode")
        }
        XCTAssertEqual(decoded.kindTitle, "Driver Throttling Storm")
        XCTAssertEqual(decoded.scopeBadge, "driver:bedrock")
        XCTAssertFalse(decoded.isErrorSeverity)

        let model = makeModel()
        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [], conditions: [decoded]))
        XCTAssertEqual(model.engineConditions, [decoded])
        XCTAssertTrue(model.bannerHealthIssues.isEmpty, "a storm is visible in Settings, not a banner")

        model.applyEventForTest(.engineHealthResult(apiKeyPresent: true, issues: [], conditions: []))
        XCTAssertTrue(model.engineConditions.isEmpty)
    }

    func testOptionalBoolRejectsNonBoolValues() {
        XCTAssertNil(EngineClient.optionalBool(from: [:], key: "flag"))
        XCTAssertNil(EngineClient.optionalBool(from: ["flag": NSNull()], key: "flag"))
        XCTAssertEqual(EngineClient.optionalBool(from: ["flag": true], key: "flag"), true)
        XCTAssertEqual(EngineClient.optionalBool(from: ["flag": false], key: "flag"), false)
        XCTAssertEqual(EngineClient.optionalBool(from: ["flag": NSNumber(value: true)], key: "flag"), true)
        XCTAssertEqual(EngineClient.optionalBool(from: ["flag": NSNumber(value: false)], key: "flag"), false)
        XCTAssertNil(EngineClient.optionalBool(from: ["flag": 1], key: "flag"))
        XCTAssertNil(EngineClient.optionalBool(from: ["flag": 0], key: "flag"))
        XCTAssertNil(EngineClient.optionalBool(from: ["flag": NSNumber(value: 1)], key: "flag"))
        XCTAssertNil(EngineClient.optionalBool(from: ["flag": NSNumber(value: 0)], key: "flag"))
        XCTAssertNil(EngineClient.optionalBool(from: ["flag": "true"], key: "flag"))

        let json = try! JSONSerialization.jsonObject(
            with: Data(#"{"true":true,"false":false,"one":1,"zero":0}"#.utf8)
        ) as! [String: Any]
        XCTAssertEqual(EngineClient.optionalBool(from: json, key: "true"), true)
        XCTAssertEqual(EngineClient.optionalBool(from: json, key: "false"), false)
        XCTAssertNil(EngineClient.optionalBool(from: json, key: "one"))
        XCTAssertNil(EngineClient.optionalBool(from: json, key: "zero"))
    }

    func testStoredSecretPresenceStatusLabels() {
        XCTAssertEqual(StoredSecretPresence.statusLabel(stored: false), "Not set")
        XCTAssertEqual(StoredSecretPresence.statusLabel(stored: true), "Stored")
    }

    func testSpawnFailureBannerWithdrawsAlongWithConditionWhenTrafficIsSwitchedOff() throws {
        let model = makeModel()
        let alert = Self.streakIssue(
            title: "bedrock standard workers are failing to start: 2 consecutive failures, none succeeded (first 4 minutes ago)",
            body: "Latest error (1 minute ago, execution exec_18f3909536a50880_ea4):\nopencode acp exited before initial session handshake"
        )
        let condition = try XCTUnwrap(EngineCondition.decode([
            "kind": "driver_spawn_failure_streak",
            "scope": ["kind": "driver", "target": "bedrock"],
            "since_epoch_s": 1_797_939_760,
            "last_seen_epoch_s": 1_797_939_940,
            "evidence": "standard: 2 consecutive pre-start failures (latest exec_18f3909536a50880_ea4)",
            "recommended_handling": "Workers on this driver are failing before their first turn.",
        ]))

        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [alert],
            conditions: [condition]
        ))
        XCTAssertEqual(model.bannerHealthIssues, [alert])
        XCTAssertEqual(model.engineConditions, [condition])

        let offSplit = DriverTrafficSplit(
            grok: 63, claude: 0, codex: 5, agy: 16, agy3p: 16, kiro: 0, bedrock: 0
        )
        model.applyEventForTest(.driverTrafficSplitResult(
            split: offSplit,
            routing: DriverEffectiveRouting(effective: offSplit, exclusions: [], allUnavailable: false)
        ))
        model.applyEventForTest(.engineHealthResult(
            apiKeyPresent: true,
            issues: [],
            conditions: []
        ))
        XCTAssertEqual(model.driverTrafficSplit.bedrock, 0)
        XCTAssertTrue(model.bannerHealthIssues.isEmpty)
        XCTAssertTrue(model.engineConditions.isEmpty)
    }

    private static func streakIssue(title: String, body: String) -> EngineHealthIssue {
        EngineHealthIssue(
            kind: "pre_start_spawn_failure_streak",
            severity: "error",
            title: title,
            body: body
        )
    }

    private func makeModel() -> ChatViewModel {
        ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock")
    }

    private final class PayloadRecorder {
        var value: [[String: Any]] = []
    }
}
