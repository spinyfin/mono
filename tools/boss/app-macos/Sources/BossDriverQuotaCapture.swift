import AppKit
import SwiftUI

/// Quiet Settings quota fixture: healthy weekly allowance, exhausted five-hour window.
@MainActor
enum BossDriverQuotaCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = ChatViewModel(paths: BossEnginePaths.production())
        let now = Int(Date().timeIntervalSince1970)
        model.driverQuota = creditSnapshot(now: now) ?? snapshot(now: now)
        model.driverEffectiveRouting = DriverEffectiveRouting.decode(from: [
            "bedrock_budget": [
                "month_key": "2026-12",
                "limit_usd": 200,
                "spent_microusd": 22_050_000,
                "spend_incomplete": false,
                "token_usage": [
                    "total_tokens": 48_200_000,
                    "cached_tokens": 45_900_000,
                    "runs_without_tokens": 2,
                ],
                "state": "ok",
                "held": false,
                "resets_at_epoch_s": now + 86_400 * 8,
            ],
            "openrouter_budget": [
                "week_key": "2026-12-28",
                "limit_usd": 50,
                "spent_microusd": 5_060_000,
                "estimated_microusd": 0,
                "reserved_microusd": 0,
                "token_usage": [
                    "total_tokens": 52_800_000,
                    "cached_tokens": 50_100_000,
                    "runs_without_tokens": 0,
                ],
                "state": "ok",
                "held": false,
                "resets_at_epoch_s": now + 86_400 * 3,
            ],
        ])
        if let arg = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-agy-credits=") }) {
            let state = String(arg.split(separator: "=").last ?? "available")
            if state != "available" {
                model.engineConditions = [EngineCondition(kind: "driver_quota_exhausted", scopeKind: "driver",
                    scopeTarget: "agy-3p", sinceEpochS: now, lastSeenEpochS: now,
                    evidence: "Weekly quota exhausted", recommendedHandling: "Wait for reset")]
            }
            if state == "flag-off" {
                model.featureFlags = [FeatureFlag(name: "agy_credit_aware", description: "AI credit dispatch",
                    category: "dispatch", defaultEnabled: true, enabled: false, capabilityPresent: nil)]
            }
        }
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 760),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView:
            Form {
                if CommandLine.arguments.contains("--capture-quota-dates") {
                    dateRows
                } else if CommandLine.arguments.contains("--capture-quota-recency") {
                    recencyRows
                } else {
                    DriverQuotaSection()
                }
            }.formStyle(.grouped).environmentObject(model)
                .frame(width: 640, height: 760))
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("driver quota capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func creditSnapshot(now: Int) -> DriverQuotaSnapshot? {
        guard let arg = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-agy-credits=") }) else { return nil }
        let state = String(arg.split(separator: "=").last ?? "available")
        let credits: [String: Any] = ["enabled": state != "disabled", "remaining_credits": state == "zero" ? 0 : 20000]
        let entries = ["agy", "agy-3p"].map { driver in
            let group = driver == "agy" ? "Gemini Models" : "Claude and GPT models"
            let used = driver == "agy" ? 99.58 : 100.0
            let raw: [String: Any] = [
                "state": "reading", "used_percent": used, "window": ["kind": "weekly"],
                "source": "agy --print /usage", "credits": credits,
                "resets_at_epoch_s": now + 271020,
                "windows": [["id": driver + "-weekly", "label": "weekly", "model_group": group,
                             "applies_to_dispatch": true, "used_percent": used, "window": ["kind": "weekly"],
                             "resets_at_epoch_s": now + 271020, "source": "agy --print /usage"]]
            ]
            return DriverQuotaEntry(driver: driver, observedAtEpochS: now, outcome: DriverQuotaOutcome.decode(raw)!)
        }
        return DriverQuotaSnapshot(entries: entries, generatedAtEpochS: now)
    }

    /// Fixed local calendar dates keep before/after captures directly comparable.
    private static var dateRows: some View {
        let calendar = Calendar.current
        let now = calendar.date(from: DateComponents(year: 2026, month: 12, day: 14, hour: 9))!
        let offsets = [0, 1, 3, 7, 14, 30]
        return Section("Driver Quota · reset date buckets") {
            ForEach(offsets, id: \.self) { offset in
                let date = calendar.date(byAdding: .day, value: offset, to: now)!
                let reset = calendar.date(bySettingHour: 14, minute: 0, second: 0, of: date)!
                DriverQuotaRow(entry: DriverQuotaEntry(driver: "claude",
                    observedAtEpochS: Int(now.timeIntervalSince1970),
                    outcome: .reading(DriverQuotaReading(usedPercent: 100, window: .weekly,
                        resetsAtEpochS: Int(reset.timeIntervalSince1970), source: "capture fixture"))),
                    now: now, checking: false)
            }
        }
    }

    private static var recencyRows: some View {
        let now = Date(timeIntervalSince1970: 1_787_000_000)
        let snapshot = DriverQuotaSnapshot.decode(["generated_at_epoch_s": 1_787_000_030])
        let boundaries: [Int] = [3540, 3600, 5340, 5400, 82800, 86400, 126000, 129600]
        return Group {
            Section("Quota refreshed between clock ticks") {
                Text(snapshot.footerText(now: now))
                DriverQuotaRow(entry: DriverQuotaEntry(driver: "claude",
                    observedAtEpochS: 1_787_000_030,
                    outcome: .reading(DriverQuotaReading(usedPercent: 7, window: .weekly,
                        source: "capture fixture"))), now: now, checking: false)
                DriverQuotaRow(entry: DriverQuotaEntry(driver: "codex",
                    observedAtEpochS: 1_787_000_030,
                    outcome: .unavailable(kind: .timeout, reason: "No response")),
                    now: now, checking: false)
            }
            Section("Relative time boundaries · past / future") {
                ForEach(boundaries, id: \.self) { seconds in
                    LabeledContent("\(seconds / 60) minutes",
                        value: "\(FriendlyDate.relative(elapsedSeconds: seconds)) / \(FriendlyDate.relative(elapsedSeconds: -seconds))")
                }
            }
        }
    }

    static func snapshot(now: Int) -> DriverQuotaSnapshot {
        if let index = CommandLine.arguments.firstIndex(of: "--capture-claude-credits"),
           index + 1 < CommandLine.arguments.count {
            let state = CommandLine.arguments[index + 1]
            let available = state == "available" || state == "aging" || state == "stale" || state == "healthy" || state == "flag-off"
            let credits: [String: Any] = state == "unknown"
                ? ["enabled": NSNull(), "claude": ["remaining_usd_cents": NSNull(), "payable": NSNull()]]
                : ["enabled": state != "disabled", "claude": [
                    "remaining_usd_cents": available ? 221005 : 0, "payable": available]]
            var snapshot = DriverQuotaSnapshot.decode([
                "entries": [["driver": "claude", "observed_at_epoch_s": state == "stale" ? now - 1826 : (state == "aging" ? now - 901 : now),
                    "outcome": ["state": "reading", "used_percent": state == "healthy" ? 20 : 100,
                        "window": ["kind": "weekly"], "resets_at_epoch_s": now + 7200,
                        "source": "claude -p /usage; OAuth usage API",
                        "credits": credits]]],
                "generated_at_epoch_s": now,
            ])
            if (state == "available" || state == "aging" || state == "stale"), case .reading(var reading) = snapshot.entries[0].outcome {
                reading.displayOnlyReason = "Running on usage credits; plan quota does not pause dispatch."
                snapshot.entries[0].outcome = .reading(reading)
            }
            return snapshot
        }
        if CommandLine.arguments.contains("--capture-quota-failed") {
            return DriverQuotaSnapshot.decode([
                "entries": ["agy", "agy-3p", "claude", "codex", "grok", "kiro"].map { driver -> [String: Any] in
                    let outcome: [String: Any] = driver.hasPrefix("agy")
                        ? ["state": "unavailable", "kind": "probe_failed", "reason": "agy quota command failed; check agy sign-in"]
                        : ["state": "reading", "used_percent": 7, "window": ["kind": "weekly"], "source": "fixture"]
                    return ["driver": driver, "observed_at_epoch_s": now, "outcome": outcome]
                },
                "generated_at_epoch_s": now, "refresh_throttled": true,
                "refresh_result": CommandLine.arguments.contains("--capture-quota-backoff")
                    ? ["refreshed": [], "checked_recently": ["claude", "codex", "grok", "kiro"], "retry_backoff": ["agy", "agy-3p"]]
                    : ["refreshed": ["agy", "agy-3p"], "checked_recently": ["claude", "codex", "grok", "kiro"], "retry_backoff": []],
            ])
        }
        if CommandLine.arguments.contains("--capture-quota-multiple-weekly") {
            let windows = [
                limit("claude-5h", group: "All models", used: 100, minutes: 300, reset: now + 6662),
                limit("claude-weekly", group: "All models", used: 42, minutes: 10080, reset: now + 604800),
                limit("claude-sonnet-weekly", group: "Sonnet", used: 63, minutes: 10080, reset: now + 518400),
                limit("claude-opus-weekly", group: "Opus", used: 18, minutes: 10080, reset: now + 432000),
            ]
            return DriverQuotaSnapshot(entries: [
                DriverQuotaEntry(driver: "claude", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                    usedPercent: 100, window: .other(minutes: 300), resetsAtEpochS: now + 6662,
                    source: "capture fixture", windows: windows
                ))),
            ], generatedAtEpochS: now)
        }
        let gemini = [
            limit("gemini-weekly", group: "Gemini Models", used: 26.3, minutes: 10080, reset: now + 604800),
            limit("gemini-5h", group: "Gemini Models", used: 100, minutes: 300, reset: now + 6662),
        ]
        let thirdParty = [
            limit("3p-weekly", group: "Claude and GPT models", used: 0, minutes: 10080, reset: now + 604800),
            limit("3p-5h", group: "Claude and GPT models", used: 0, minutes: 300, reset: now + 18000),
        ]
        let pacing = [
            DriverPacingStatus(
                driver: "agy",
                cap: 0,
                activeWorkers: 0,
                reason: "Gemini Models: 5h projected at 100.0% (>= 95% ceiling); holding new workers until reset",
                groups: [
                    DriverModelGroupPacing(
                        id: "gemini-5h",
                        label: "5h",
                        modelGroup: "Gemini Models",
                        windowMinutes: 300,
                        remainingBps: 0,
                        remainingSecs: 6662,
                        resetsAtEpochS: now + 6662,
                        resumeAtEpochS: now + 6662,
                        activeWorkers: 0,
                        cap: 0,
                        burnBpsPerWorkerHour: 815,
                        reason: "Gemini Models: 5h projected at 100.0% (>= 95% ceiling); holding new workers until reset"
                    ),
                ],
                tokensPerWorkerHour: 28_780,
                requestsPerWorkerHourTenths: 30,
                measuredRuns: 4
            ),
            DriverPacingStatus(
                driver: "claude",
                cap: 2,
                activeWorkers: 1,
                reason: "62.0% of Current session left over 3h00m (8.15%/worker-h prior -> cap 2)",
                tokensPerWorkerHour: 325_201,
                requestsPerWorkerHourTenths: 133,
                measuredRuns: 15
            ),
            DriverPacingStatus(
                driver: "codex",
                cap: 4,
                activeWorkers: 2,
                overrideMode: .cap(maxWorkers: 4),
                reason: "Concurrency capped at 4 workers by override",
                tokensPerWorkerHour: 128_550,
                requestsPerWorkerHourTenths: 180,
                measuredRuns: 6
            ),
            DriverPacingStatus(
                driver: "grok",
                cap: nil,
                activeWorkers: 0,
                reason: "Uncapped: provider reports no short-window quota",
                tokensPerWorkerHour: 27_177,
                requestsPerWorkerHourTenths: 20,
                measuredRuns: 2
            ),
        ]
        return DriverQuotaSnapshot(entries: [
            DriverQuotaEntry(driver: "agy", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 26.3, window: .weekly, resetsAtEpochS: now + 604800,
                source: "agy --print /usage", windows: gemini
            ))),
            DriverQuotaEntry(driver: "agy-3p", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 0, window: .weekly, resetsAtEpochS: now + 604800,
                source: "agy --print /usage", windows: thirdParty
            ))),
            DriverQuotaEntry(driver: "kiro", observedAtEpochS: now, outcome: .reading(DriverQuotaReading(
                usedPercent: 0.2, window: .other(minutes: 0), resetsAtText: "2027-01-01",
                source: "kiro-cli chat --v3 /usage (private PTY)",
                windows: [DriverQuotaLimit(id: "plan-credits", label: "Plan credits (20.07 of 9326)",
                    appliesToDispatch: false, reading: DriverQuotaReading(usedPercent: 0.2,
                        window: .other(minutes: 0), resetsAtText: "2027-01-01",
                        source: "kiro-cli chat --v3 /usage (private PTY)"))],
                displayOnlyReason: "Plan credits only; trial and add-on credits may extend usage."
            ))),
        ], generatedAtEpochS: now, pendingDrivers: ["claude", "codex", "grok"], pacing: pacing)
    }

    private static func limit(_ id: String, group: String, used: Double, minutes: Int, reset: Int) -> DriverQuotaLimit {
        DriverQuotaLimit(id: id, label: minutes == 300 ? "5h" : "weekly",
            modelGroup: group, appliesToDispatch: true,
            reading: DriverQuotaReading(usedPercent: used,
                window: minutes == 10080 ? .weekly : .other(minutes: minutes),
                resetsAtEpochS: reset, source: "agy --print /usage"))
    }
}
