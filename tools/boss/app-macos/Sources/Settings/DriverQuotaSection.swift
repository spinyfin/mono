import SwiftUI

/// Mirror of the engine's `DriverQuotaSnapshot` — what each driver's own
/// provider reports the maintainer has consumed of the current subscription
/// window.
///
/// The app is a thin renderer here by design. It never invokes a driver,
/// never parses driver output, and never computes a percentage: fetching,
/// parsing and caching all live in the engine (`boss-engine-driver-quota`),
/// and this file only knows how to decode what the engine sends and how to
/// phrase it.
///
/// The one property worth stating loudly: **there is no optional
/// percentage**. A driver entry is either a `.reading` carrying a real
/// provider figure or a `.unavailable` carrying a reason. That is deliberate
/// — a quota pane that renders a broken fetch as a blank, a zero, or a dash
/// reads exactly like "plenty of headroom" at the moment the truth matters
/// most, so the type makes that rendering unrepresentable.

/// The window a reading describes.
enum DriverQuotaWindow: Equatable, Sendable {
    case weekly
    /// Any other provider window, in whole minutes. `0` means the provider
    /// did not say — reported as unknown rather than assumed weekly.
    case other(minutes: Int)

    /// Short label for the pane. Never claims "this week" for a window the
    /// provider did not describe as a week.
    var label: String {
        switch self {
        case .weekly: return "this week"
        case .other(let minutes) where minutes <= 0: return "current period"
        case .other(let minutes) where minutes % (24 * 60) == 0:
            let days = minutes / (24 * 60)
            return days == 1 ? "today" : "last \(days) days"
        case .other(let minutes) where minutes % 60 == 0: return "last \(minutes / 60) hours"
        case .other(let minutes): return "last \(minutes) min"
        }
    }
}

/// Why a driver's figure is missing. Mirrors the engine's typed failure kind
/// so the pane can phrase a remedy instead of showing a bare error.
enum DriverQuotaFailureKind: String, Equatable, Sendable {
    case notInstalled = "not_installed"
    case notAuthenticated = "not_authenticated"
    case probeFailed = "probe_failed"
    case unparseable = "unparseable"
    case timeout
    case notReported = "not_reported"

    /// Two or three words naming the failure, shown where a percentage would
    /// otherwise be. Never an empty string and never a dash — the reader has
    /// to be able to tell this apart from a real 0%.
    var shortLabel: String {
        switch self {
        case .notInstalled: return "Not installed"
        case .notAuthenticated: return "Not signed in"
        case .probeFailed: return "Check failed"
        case .unparseable: return "Unrecognized output"
        case .timeout: return "Timed out"
        case .notReported: return "Quota not reported"
        }
    }
}

/// A provider-reported figure.
struct DriverQuotaReading: Equatable, Sendable {
    var usedPercent: Double
    var window: DriverQuotaWindow
    /// Epoch seconds, when the provider gave a machine-readable instant.
    var resetsAtEpochS: Int?
    /// The provider's own reset phrasing, when that is all it offers.
    var resetsAtText: String?
    /// Which mechanism produced this figure — shown so the reader can tell
    /// a provider figure from anything else at a glance.
    var source: String
    var windows: [DriverQuotaLimit] = []
    var displayOnlyReason: String?
    var credits: DriverCreditState?

    var displayWindows: [DriverQuotaLimit] {
        windows.isEmpty ? [DriverQuotaLimit(id: "current", label: "", reading: self)] : windows
    }

    func creditCapacityFresh(now: Date, observedAtEpochS: Int) -> Bool {
        let age = Int(now.timeIntervalSince1970) - observedAtEpochS
        return age >= 0 && age <= 2 * 15 * 60 + 25 && displayOnlyReason != nil
            && credits?.available == true
    }

    func currentDisplayReason(now: Date, observedAtEpochS: Int) -> String? {
        guard (credits?.claude == nil && credits?.codex == nil) || creditCapacityFresh(now: now, observedAtEpochS: observedAtEpochS) else { return nil }
        return displayOnlyReason
    }

    func bindingWindow(now: Date, observedAtEpochS: Int) -> DriverQuotaLimit? {
        // Keep the unknown-reset display fallback aligned with
        // DRIVER_REPROBE_SECS in engine/work-db/src/driver_exhaustion.rs.
        // This selects the highlighted reading; failed-request holds live in engine routing.
        if currentDisplayReason(now: now, observedAtEpochS: observedAtEpochS) != nil { return nil }
        let retry = observedAtEpochS + 15 * 60
        return displayWindows.filter {
            $0.appliesToDispatch && $0.exhausted(now: now)
                && ($0.reading.resetsAtEpochS != nil || retry > Int(now.timeIntervalSince1970))
        }.max { ($0.reading.resetsAtEpochS ?? retry) < ($1.reading.resetsAtEpochS ?? retry) }
    }
}

struct DriverQuotaLimit: Equatable, Sendable, Identifiable {
    var id: String
    var label: String
    var modelGroup: String?
    var appliesToDispatch: Bool = true
    var reading: DriverQuotaReading

    var title: String {
        let period: String
        switch reading.window {
        case .weekly: period = "Weekly"
        case .other(minutes: 300): period = "Five-hour"
        case .other(minutes: 0): period = label.isEmpty ? "Current period" : label
        default: period = reading.window.label
        }
        return [modelGroup, period].compactMap { $0 }.joined(separator: " · ")
    }

    func exhausted(now: Date) -> Bool {
        reading.usedPercent >= 100 && (reading.resetsAtEpochS.map { $0 > Int(now.timeIntervalSince1970) } ?? true)
    }
}

/// One driver's result: a figure, an explicit failure, or not yet known.
enum DriverQuotaOutcome: Equatable, Sendable {
    case reading(DriverQuotaReading)
    case unavailable(kind: DriverQuotaFailureKind, reason: String)
    /// The engine has not completed a probe cycle in this process yet.
    /// Distinct from `.unavailable(.probeFailed, …)`: nothing has failed.
    case pending
    /// This driver has no provider quota probe; Boss's own dollar limit bounds
    /// its spend.
    case notTracked
}

extension DriverQuotaOutcome {
    /// Headline shown where a percentage would otherwise be.
    func headline(checking: Bool) -> String {
        switch self {
        case .reading(let reading):
            return "\(reading.usedPercentText) used"
        case .unavailable(let kind, _):
            return kind.shortLabel
        case .notTracked:
            return "No spend data"
        case .pending:
            return checking ? "Checking…" : "Not checked yet"
        }
    }

    /// Warning glyph is only for a typed failure, never for "not yet known".
    var showsWarning: Bool {
        if case .unavailable = self { return true }
        return false
    }
}

/// The state of a driver's local dollar limit, mirroring the engine's
/// budget states. The 90%/100% thresholds and the orange/red colours are the
/// ones the engine uses for its budget conditions.
enum DriverSpendState: Equatable, Sendable {
    case ok
    case nearLimit
    case limitReached
    case unavailable

    var label: String {
        switch self {
        case .ok: return "OK"
        case .nearLimit: return "Near limit"
        case .limitReached: return "Limit reached"
        case .unavailable: return "Spend unavailable"
        }
    }

    var color: Color {
        switch self {
        case .ok: return .secondary
        case .nearLimit: return .orange
        case .limitReached, .unavailable: return .red
        }
    }

    var barColor: Color {
        switch self {
        case .ok: return .accentColor
        case .nearLimit: return .orange
        case .limitReached, .unavailable: return .red
        }
    }
}

/// A driver whose quota is a local dollar limit rather than a provider
/// percentage: Bedrock monthly, OpenRouter weekly. One shape for both so the
/// card can render the same line, bar and token count.
struct DriverSpendLimit: Equatable, Sendable {
    enum Period: Equatable, Sendable {
        case monthly
        case weekly

        var title: String {
            switch self {
            case .monthly: return "Monthly"
            case .weekly: return "Weekly"
            }
        }

        var tokenPeriod: String {
            switch self {
            case .monthly: return "this month"
            case .weekly: return "this week"
            }
        }
    }

    var period: Period
    var limitUsd: Int?
    var spentMicrousd: Int?
    var spendIncomplete: Bool
    var state: DriverSpendState
    var reason: String?
    var resetsAtEpochS: Int
    var isEstimated: Bool
    var tokenUsage: DriverTokenUsage?

    init(bedrock budget: BedrockMonthlyBudgetStatus) {
        period = .monthly
        limitUsd = budget.limitUsd
        spentMicrousd = budget.spentMicrousd
        spendIncomplete = budget.spendIncomplete
        state = switch budget.state {
        case .ok: .ok
        case .nearLimit: .nearLimit
        case .limitReached: .limitReached
        case .unavailable: .unavailable
        }
        reason = budget.reason
        if spentMicrousd == nil { state = .unavailable }
        resetsAtEpochS = budget.resetsAtEpochS
        // Bedrock spend is always a list-price estimate, never the AWS bill.
        isEstimated = true
        tokenUsage = budget.tokenUsage
    }

    init(openrouter budget: OpenRouterWeeklyBudgetStatus) {
        period = .weekly
        limitUsd = budget.limitUsd
        spentMicrousd = budget.spentMicrousd
        spendIncomplete = budget.spendIncomplete
        state = switch budget.state {
        case .ok: .ok
        case .nearLimit: .nearLimit
        case .limitReached: .limitReached
        case .unavailable: .unavailable
        }
        reason = budget.reason
        if spentMicrousd == nil { state = .unavailable }
        resetsAtEpochS = budget.resetsAtEpochS
        isEstimated = budget.spentMicrousd != nil
            && ((budget.estimatedMicrousd ?? 0) > 0
                || (budget.reservedMicrousd ?? 0) > 0
                || budget.spendIncomplete)
        tokenUsage = budget.tokenUsage
    }

    var amountText: String? {
        guard let spentMicrousd else { return nil }
        let amount = BedrockMonthlyBudgetStatus.formatMicrousd(spentMicrousd)
        return spendIncomplete ? "at least \(amount)" : amount
    }

    var limitText: String? {
        limitUsd.map { "$\($0)" }
    }

    var percent: Double? {
        guard let limitUsd, limitUsd > 0, let spentMicrousd else { return nil }
        return Double(spentMicrousd) / 1_000_000 / Double(limitUsd) * 100
    }

    /// Whole percent, truncated so a just-below-limit figure never reads
    /// "100%" while the engine still calls it near limit.
    var percentText: String? {
        percent.map { "\(Int($0))%" }
    }

    var barPercent: Double {
        min(max(percent ?? 0, 0), 100)
    }

    /// A bar needs a real spend and a positive limit. An unreadable spend or a
    /// zero limit never draws an empty track that could read as "$0 used".
    var showsBar: Bool {
        state != .unavailable && spentMicrousd != nil && (limitUsd ?? 0) > 0
    }

    var tokenLine: String? {
        guard let tokenUsage else { return nil }
        let unit = tokenUsage.totalTokens == 1 ? "token" : "tokens"
        return "\(Self.compactTokens(tokenUsage.totalTokens)) \(unit) \(period.tokenPeriod)"
    }

    var cachedDetail: String? {
        guard let tokenUsage else { return nil }
        let cached = Self.compactTokens(tokenUsage.cachedTokens)
        guard tokenUsage.totalTokens > 0 else {
            return "Cached reads: \(cached)"
        }
        let share = Int((Double(tokenUsage.cachedTokens) / Double(tokenUsage.totalTokens) * 100).rounded())
        return "Cached reads: \(cached) (\(share)% of tokens)"
    }

    var missingTokenDataNote: String? {
        guard let tokenUsage, tokenUsage.runsWithoutTokens > 0 else { return nil }
        let count = tokenUsage.runsWithoutTokens
        let runs = count == 1 ? "1 run" : "\(count) runs"
        return "\(runs) \(count == 1 ? "has" : "have") no token data yet."
    }

    func resetText(now: Date) -> String? {
        switch period {
        case .monthly:
            return FriendlyDate.dateOnly(epochSeconds: resetsAtEpochS, now: now)
        case .weekly:
            return FriendlyDate.format(epochSeconds: resetsAtEpochS, now: now)
        }
    }

    /// `Monthly: $22.05 est. of $200 (11%), resets Feb 1`
    func line(now: Date) -> String {
        let reset = resetText(now: now).map { ", resets \($0)" } ?? ""
        guard let amountText else {
            return "\(period.title): spend unavailable\(reset)"
        }
        guard let limitText else {
            return "\(period.title): \(amountText), limit unreadable\(reset)"
        }
        var line = "\(period.title): \(amountText)\(isEstimated ? " est." : "") of \(limitText)"
        if limitUsd == 0 && state == .limitReached {
            // With enforcement off the engine reports OK: nothing is stopped.
            line += " (stopped)"
        } else if let percentText {
            line += " (\(percentText))"
        }
        return line + reset
    }

    static func compactTokens(_ count: Int) -> String {
        UsageSeriesNumber.compact(Double(max(count, 0)))
    }
}

/// One driver's entry in the snapshot.
struct DriverQuotaEntry: Equatable, Sendable, Identifiable {
    var driver: String
    /// When this outcome was produced. Present on failures too — "we tried
    /// at 14:03 and it failed" is information the reader needs.
    var observedAtEpochS: Int
    var outcome: DriverQuotaOutcome

    var id: String { driver }

    /// Title-cased driver name, reusing the traffic-split slug mapping when
    /// the slug is one Boss knows, so the two Engine-pane sections name the
    /// same drivers identically.
    var displayName: String {
        DriverSlug(rawValue: driver)?.displayName ?? driver
    }
}

/// Why dispatch is holding or running a driver. Mirrors the engine's
/// `DriverDispatchState`; the card never infers this from credits or windows.
enum DriverDispatchState: String, Equatable, Sendable {
    case available
    case runningOnCredits = "running_on_credits"
    case waitingForFreshCredits = "waiting_for_fresh_credits"
    case quotaHeld = "quota_held"
    case providerRefusal = "provider_refusal"
    case billingLimit = "billing_limit"
    case credentials
    case cliAdmission = "cli_admission"
    case pacingHeld = "pacing_held"
    case paced
    /// Engine/app skew: an unrecognised hold still renders as a hold.
    case unknown

    var holdsDispatch: Bool {
        switch self {
        case .available, .runningOnCredits, .paced: return false
        default: return true
        }
    }
}

/// Per-driver dispatch hold as allocation sees it.
struct DriverDispatchStatus: Equatable, Sendable {
    var driver: String
    var state: DriverDispatchState
    var explanation: String
    var untilEpochS: Int?

    static func decode(_ raw: [String: Any]) -> DriverDispatchStatus? {
        guard let driver = raw["driver"] as? String, !driver.isEmpty,
              let explanation = raw["explanation"] as? String,
              let stateRaw = raw["state"] as? String, !stateRaw.isEmpty
        else { return nil }
        return DriverDispatchStatus(
            driver: driver,
            state: DriverDispatchState(rawValue: stateRaw) ?? .unknown,
            explanation: explanation,
            untilEpochS: (raw["until_epoch_s"] as? NSNumber)?.intValue
        )
    }
}

/// Everything the Engine settings pane renders.
struct DriverQuotaSnapshot: Equatable, Sendable {
    var entries: [DriverQuotaEntry] = []
    /// When the last probe cycle finished. `nil` means no cycle has run in
    /// this engine process yet — rendered as "not checked yet", never as a
    /// zero timestamp.
    var generatedAtEpochS: Int?
    /// The engine declined an explicit refresh because one ran very
    /// recently. Surfaced so a reader who pressed Refresh and saw nothing
    /// change learns why.
    var refreshThrottled: Bool = false
    /// Drivers whose probe is still running for the request this snapshot
    /// answers. Empty means nothing is left to wait for.
    var pendingDrivers: [String] = []
    var refreshResult: DriverQuotaRefreshResult?
    /// Per-driver short-window concurrency pacing caps and explanations.
    var pacing: [DriverPacingStatus] = []
    /// Engine dispatch hold per driver. Empty on older engines; the card then
    /// shows probe headlines only and does not infer a pause from credits.
    var dispatch: [DriverDispatchStatus] = []

    static let empty = DriverQuotaSnapshot()

    /// `true` before the engine has ever answered with a completed cycle.
    var neverChecked: Bool { generatedAtEpochS == nil }
}

/// Engine scheduling decisions for the most recent Refresh or Retry.
struct DriverQuotaRefreshResult: Equatable, Sendable {
    var refreshed: [String] = []
    var checkedRecently: [String] = []
    var retryBackoff: [String] = []

    var text: String {
        func names(_ drivers: [String]) -> String {
            drivers.map { DriverSlug(rawValue: $0)?.displayName ?? $0 }.joined(separator: ", ")
        }
        var parts: [String] = []
        if !refreshed.isEmpty { parts.append("Refreshed \(names(refreshed))") }
        if !checkedRecently.isEmpty { parts.append(refreshed.isEmpty ? "Checked very recently" : "others checked recently") }
        if !retryBackoff.isEmpty { parts.append("Retry \(names(retryBackoff)) in a few seconds") }
        return parts.isEmpty ? "No quota probe available" : parts.joined(separator: "; ")
    }
}

// MARK: - Decoding

extension DriverQuotaSnapshot {
    /// Decode the `snapshot` payload of a `driver_quota_usage_result` event.
    ///
    /// Unknown or malformed entries are dropped rather than half-decoded:
    /// a partly-decoded entry would surface as a plausible-looking figure,
    /// which is the one outcome this feature must never produce. A dropped
    /// entry simply does not appear, and the pane's own per-driver roster
    /// then renders it as "no result from the engine".
    static func decode(_ payload: [String: Any]) -> DriverQuotaSnapshot {
        let rawEntries = payload["entries"] as? [[String: Any]] ?? []
        let rawPacing = payload["pacing"] as? [[String: Any]] ?? []
        let rawDispatch = payload["dispatch"] as? [[String: Any]] ?? []
        return DriverQuotaSnapshot(
            entries: rawEntries.compactMap(DriverQuotaEntry.decode),
            generatedAtEpochS: (payload["generated_at_epoch_s"] as? NSNumber)?.intValue,
            refreshThrottled: (payload["refresh_throttled"] as? NSNumber)?.boolValue ?? false,
            pendingDrivers: payload["pending_drivers"] as? [String] ?? [],
            refreshResult: (payload["refresh_result"] as? [String: Any]).map {
                DriverQuotaRefreshResult(refreshed: $0["refreshed"] as? [String] ?? [],
                    checkedRecently: $0["checked_recently"] as? [String] ?? [],
                    retryBackoff: $0["retry_backoff"] as? [String] ?? [])
            },
            pacing: rawPacing.compactMap(DriverPacingStatus.decode),
            dispatch: rawDispatch.compactMap(DriverDispatchStatus.decode)
        )
    }
}

extension DriverQuotaEntry {
    static func decode(_ raw: [String: Any]) -> DriverQuotaEntry? {
        guard let driver = raw["driver"] as? String, !driver.isEmpty,
              let observedAt = (raw["observed_at_epoch_s"] as? NSNumber)?.intValue,
              let rawOutcome = raw["outcome"] as? [String: Any],
              let outcome = DriverQuotaOutcome.decode(rawOutcome)
        else { return nil }
        return DriverQuotaEntry(driver: driver, observedAtEpochS: observedAt, outcome: outcome)
    }
}

extension DriverQuotaOutcome {
    static func decode(_ raw: [String: Any]) -> DriverQuotaOutcome? {
        switch raw["state"] as? String {
        case "reading":
            // A reading with no percentage is not a reading. Rejecting it
            // here is what keeps a malformed payload from rendering as 0%.
            guard let percent = (raw["used_percent"] as? NSNumber)?.doubleValue, percent.isFinite else { return nil }
            var windows: [DriverQuotaLimit] = []
            if let rawWindows = raw["windows"] {
                guard let values = rawWindows as? [[String: Any]] else { return nil }
                for value in values {
                    guard let id = value["id"] as? String,
                          let label = value["label"] as? String,
                          let applies = value["applies_to_dispatch"] as? Bool,
                          let used = (value["used_percent"] as? NSNumber)?.doubleValue, used.isFinite,
                          !windows.contains(where: { $0.id == id })
                    else { return nil }
                    windows.append(DriverQuotaLimit(id: id, label: label,
                        modelGroup: value["model_group"] as? String, appliesToDispatch: applies,
                        reading: DriverQuotaReading(usedPercent: used,
                            window: DriverQuotaWindow.decode(value["window"] as? [String: Any]),
                            resetsAtEpochS: (value["resets_at_epoch_s"] as? NSNumber)?.intValue,
                            resetsAtText: value["resets_at_text"] as? String,
                            source: value["source"] as? String ?? "unknown")))
                }
            }
            return .reading(DriverQuotaReading(
                usedPercent: percent,
                window: DriverQuotaWindow.decode(raw["window"] as? [String: Any]),
                resetsAtEpochS: (raw["resets_at_epoch_s"] as? NSNumber)?.intValue,
                resetsAtText: raw["resets_at_text"] as? String,
                source: raw["source"] as? String ?? "unknown",
                windows: windows,
                displayOnlyReason: raw["display_only_reason"] as? String,
                credits: DriverCreditState.decode(raw["credits"])
            ))
        case "unavailable":
            let kind = (raw["kind"] as? String).flatMap(DriverQuotaFailureKind.init(rawValue:)) ?? .probeFailed
            let reason = (raw["reason"] as? String) ?? "no reason given"
            return .unavailable(kind: kind, reason: reason)
        default:
            return nil
        }
    }
}

extension DriverQuotaWindow {
    static func decode(_ raw: [String: Any]?) -> DriverQuotaWindow {
        guard let raw else { return .other(minutes: 0) }
        switch raw["kind"] as? String {
        case "weekly": return .weekly
        default: return .other(minutes: (raw["minutes"] as? NSNumber)?.intValue ?? 0)
        }
    }
}

// MARK: - Presentation

extension DriverQuotaReading {
    /// The percentage as the pane shows it: one decimal only when the
    /// provider gave a fractional figure, so "3%" does not become "3.0%".
    var usedPercentText: String {
        if usedPercent == usedPercent.rounded() {
            return "\(Int(usedPercent))%"
        }
        return String(format: "%.1f%%", usedPercent)
    }

    /// "resets …" clause, or `nil` when the provider gave no reset info.
    /// Prefers the normalised instant every driver's parser now produces,
    /// falling back to the provider's own wording only for the rare clause
    /// the engine's parser could not turn into an instant.
    func resetsText(now: Date, calendar: Calendar = .current) -> String? {
        if let epoch = resetsAtEpochS, epoch > 0 {
            let date = Date(timeIntervalSince1970: TimeInterval(epoch))
            // "reset" (past tense) for an instant that has already elapsed —
            // never phrase an already-past reset as if it were still ahead.
            let verb = date <= now ? "reset" : "resets"
            return "\(verb) \(Self.formattedResetInstant(date, now: now, calendar: calendar))"
        }
        if let text = resetsAtText, !text.isEmpty {
            return "resets \(text)"
        }
        return nil
    }

    /// Friendly local dates shared by resets, pause badges and explanations.
    /// Delegates to `FriendlyDate` so Driver Quota stays aligned with every
    /// other macOS timestamp surface.
    static func formattedResetInstant(_ date: Date, now: Date, calendar: Calendar = .current) -> String {
        FriendlyDate.format(date, now: now, calendar: calendar)
    }

    /// Exact local timestamp for hover details, including seconds and UTC offset.
    static func absoluteResetInstant(_ epoch: Int?, calendar: Calendar = .current) -> String? {
        FriendlyDate.absolute(epochSeconds: epoch, calendar: calendar)
    }

}

extension DriverQuotaSnapshot {
    /// "Checked 4 minutes ago" / "Not checked yet". Never renders a bare
    /// figure without this alongside — a stale number presented as current
    /// is worse than no number.
    func checkedText(now: Date) -> String {
        guard let generated = generatedAtEpochS else { return "Not checked yet" }
        let age = Int(now.timeIntervalSince1970) - generated
        return "Checked \(Self.ageText(seconds: age))"
    }

    func footerText(now: Date) -> String {
        guard let refreshResult else { return checkedText(now: now) }
        return "\(checkedText(now: now)) · \(refreshResult.text)"
    }

    static func ageText(seconds: Int) -> String {
        // Observations can arrive after the pane’s last clock tick.
        FriendlyDate.relative(elapsedSeconds: max(0, seconds))
    }
}

/// The "Driver Quota" section of the Engine settings pane: what each
/// driver's *provider* says is left of the maintainer's subscription window,
/// each implemented driver side by side.
///
/// # A thin renderer, on purpose
///
/// Everything hard — invoking each CLI, parsing each provider's output
/// format, caching, rate-limiting — happens in the engine
/// (`boss-engine-driver-quota`). This view only decides how to phrase what it
/// was handed. It never shells out and never computes a percentage.
///
/// # Failure is a first-class rendering
///
/// Every driver in the roster gets a row, always. A driver the engine could
/// not read shows its typed failure and a one-line reason where the
/// percentage would be — not a blank, not a dash, not a zero. This is the
/// whole point of the pane: a quota display that renders a broken fetch as
/// nothing reads as "plenty of headroom" precisely when the maintainer most
/// needs the truth, so a healthy 0% and a failed probe are given visibly
/// different treatments (a filled bar track and a percentage versus a warning
/// glyph and a label).
///
/// Staleness gets the same treatment: no figure is ever shown without the
/// "Checked …" line, and the engine's throttle decision is surfaced rather
/// than leaving a reader who pressed Refresh wondering why nothing moved.
struct DriverQuotaSection: View {
    /// How often the visible pane refreshes its "Checked … ago" text. Hosted
    /// tests shorten this so the hidden-window tick behaviour is observable.
    var tickPeriod: TimeInterval = 60

    var body: some View {
        WindowScopedOrLegacyModel {
            DriverQuotaSectionBody(tickPeriod: tickPeriod)
        }
    }

    static func resolvedPacing(
        driver: String,
        routing: DriverEffectiveRouting,
        quota: DriverQuotaSnapshot
    ) -> DriverPacingStatus? {
        DriverQuotaSectionBody.resolvedPacing(driver: driver, routing: routing, quota: quota)
    }

    static let staleThreshold: TimeInterval = DriverQuotaSectionBody.staleThreshold

    static func roster(from snapshot: DriverQuotaSnapshot) -> [DriverQuotaEntry] {
        DriverQuotaSectionBody.roster(from: snapshot)
    }
}

private struct DriverQuotaSectionBody: View {
    @EnvironmentObject private var source: SettingsModelSource
    private var chatModel: ChatViewModel { source.model }

    /// Re-rendered once a minute while the window is visible so
    /// "Checked 4 min ago" does not sit there claiming to be fresh while the
    /// pane stays open. The tick publisher is mounted only while the window
    /// can be seen; returning refreshes `now` once.
    @State private var now: Date = Date()
    private let tickPeriod: TimeInterval

    init(tickPeriod: TimeInterval) {
        self.tickPeriod = tickPeriod
    }

    var body: some View {
        let _ = SettingsPaneDiagnostics.recordDriverQuotaPaneEvaluation(
            now: now, windowIsVisible: source.windowIsVisible
        )
        let roster = DriverQuotaSection.roster(from: chatModel.driverQuota)
        Section {
            ForEach(roster, id: \.driver) { entry in
                DriverQuotaRow(
                    entry: entry,
                    now: now,
                    checking: chatModel.driverQuota.pendingDrivers.contains(entry.driver),
                    retry: { chatModel.refreshDriverQuota(force: true, driver: entry.driver) },
                    pacing: DriverQuotaSection.resolvedPacing(
                        driver: entry.driver,
                        routing: chatModel.driverEffectiveRouting,
                        quota: chatModel.driverQuota
                    ),
                    onSelectOverride: { mode in
                        chatModel.setDriverPacingOverride(driver: entry.driver, mode)
                    },
                    dispatch: chatModel.driverQuota.dispatch.first(where: { $0.driver == entry.driver }),
                    bedrockConcurrency: entry.driver == DriverSlug.bedrock.rawValue
                        ? chatModel.driverEffectiveRouting.bedrockConcurrency : nil,
                    bedrockBudget: entry.driver == DriverSlug.bedrock.rawValue
                        ? chatModel.driverEffectiveRouting.bedrockBudget : nil,
                    openrouterBudget: entry.driver == DriverSlug.openrouter.rawValue
                        ? chatModel.driverEffectiveRouting.openrouterBudget : nil
                )
            }
            HStack(spacing: 8) {
                Text(chatModel.isRefreshingDriverQuota
                     ? "Checking…"
                     : chatModel.driverQuota.footerText(now: now))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .help(FriendlyDate.absolute(epochSeconds: chatModel.driverQuota.generatedAtEpochS) ?? "")
                if chatModel.driverQuota.refreshThrottled && chatModel.driverQuota.refreshResult == nil {
                    Text("· refresh declined, checked very recently")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if chatModel.isRefreshingDriverQuota {
                    ProgressView().controlSize(.small)
                }
                Button("Refresh") {
                    chatModel.refreshDriverQuota(force: true)
                }
                .disabled(chatModel.isRefreshingDriverQuota)
            }
            .padding(.top, 2)
        } header: {
            Text("Driver Quota")
        }
        .background {
            if source.windowIsVisible {
                DriverQuotaTick(period: tickPeriod) { now = $0 }
                    .frame(width: 0, height: 0)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
            }
        }
        .onChange(of: source.windowIsVisible) { _, visible in
            if visible { now = Date() }
        }
        .onAppear { chatModel.refreshFeatureFlags() }
    }

    static func resolvedPacing(
        driver: String,
        routing: DriverEffectiveRouting,
        quota: DriverQuotaSnapshot
    ) -> DriverPacingStatus? {
        routing.pacing.first(where: { $0.driver == driver })
            ?? quota.pacing.first(where: { $0.driver == driver })
    }

    /// How old a row's own reading has to be, in absolute wall-clock terms,
    /// before it is flagged as stale — hours, not minutes, so the normal
    /// ~15-minute refresh cadence never trips it. Measured against `now`
    /// rather than against the rest of the roster: partial refreshes preserve
    /// each cached reading and its own observation time. The case that matters:
    /// the engine has stopped refreshing and this reading is genuinely old.
    static let staleThreshold: TimeInterval = 2 * 60 * 60

    /// Every allocatable driver, in a stable order, with the engine's
    /// entry where there is one.
    ///
    /// A driver the engine omitted entirely still gets a row, marked as
    /// having produced no result. Silently dropping it would be exactly the
    /// "quietly skip a driver that failed" behaviour this pane exists to
    /// prevent — the roster is the app's own guarantee that the reader sees
    /// eight drivers or is told why they do not.
    static func roster(from snapshot: DriverQuotaSnapshot) -> [DriverQuotaEntry] {
        let known = Dictionary(uniqueKeysWithValues: snapshot.entries.map { ($0.driver, $0) })
        return DriverSlug.allCases
            .map(\.rawValue)
            .sorted()
            .map { slug in
                if slug == DriverSlug.bedrock.rawValue || slug == DriverSlug.openrouter.rawValue {
                    return known[slug]
                        ?? DriverQuotaEntry(driver: slug, observedAtEpochS: 0, outcome: .notTracked)
                }
                if let known = known[slug] {
                    return known
                }
                if snapshot.neverChecked || snapshot.pendingDrivers.contains(slug) {
                    return DriverQuotaEntry(
                        driver: slug,
                        observedAtEpochS: 0,
                        outcome: .pending
                    )
                }
                return DriverQuotaEntry(
                    driver: slug,
                    observedAtEpochS: snapshot.generatedAtEpochS ?? 0,
                    outcome: .unavailable(
                        kind: .probeFailed,
                        reason: "the engine returned no result for this driver"
                    )
                )
            }
    }
}

/// Minute clock for the quota "Checked … ago" line. Mounted only while the
/// Settings window can be seen; `dismantleNSView` invalidates the timer so a
/// hidden or closed Engine tab cannot keep ticking.
private struct DriverQuotaTick: NSViewRepresentable {
    let period: TimeInterval
    let onTick: @MainActor (Date) -> Void

    func makeNSView(context: Context) -> Probe {
        let probe = Probe()
        probe.period = period
        probe.onTick = onTick
        probe.start()
        return probe
    }

    func updateNSView(_ probe: Probe, context: Context) {
        probe.period = period
        probe.onTick = onTick
    }

    static func dismantleNSView(_ probe: Probe, coordinator: ()) {
        probe.stop()
    }

    final class Probe: NSView {
        var period: TimeInterval = 60
        var onTick: (@MainActor (Date) -> Void)?
        private var timer: Timer?

        func start() {
            guard timer == nil else { return }
            let timer = Timer(timeInterval: period, repeats: true) { [weak self] _ in
                Task { @MainActor in self?.onTick?(Date()) }
            }
            RunLoop.main.add(timer, forMode: .common)
            self.timer = timer
        }

        func stop() {
            timer?.invalidate()
            timer = nil
        }
    }
}

/// One driver's row: name, figure or failure, short-window concurrency cap,
/// and the "as of" that makes the figure meaningful.
struct DriverQuotaRow: View {
    let entry: DriverQuotaEntry
    let now: Date
    let checking: Bool
    var retry: (() -> Void)?
    var pacing: DriverPacingStatus? = nil
    var onSelectOverride: ((DriverPacingOverride) -> Void)? = nil
    /// Engine hold decision. When present, the card renders it and does not
    /// infer a pause from credits, freshness, or quota windows.
    var dispatch: DriverDispatchStatus? = nil
    /// Set on the Bedrock row only: the one live figure it has, as AWS
    /// publishes no quota to probe.
    var bedrockConcurrency: BedrockConcurrencyLimit? = nil
    /// Set on the Bedrock row only: its local monthly dollar limit.
    var bedrockBudget: BedrockMonthlyBudgetStatus? = nil
    /// Set on the OpenRouter row only. The engine's OpenRouter dispatch status
    /// never covers the weekly limit, so that hold is read from here.
    var openrouterBudget: OpenRouterWeeklyBudgetStatus? = nil

    var spendLimit: DriverSpendLimit? {
        if let bedrockBudget { return DriverSpendLimit(bedrock: bedrockBudget) }
        if let openrouterBudget { return DriverSpendLimit(openrouter: openrouterBudget) }
        return nil
    }

    /// "Workers unknown" would contradict a row that reports live occupancy.
    var showsWorkersText: Bool {
        if spendLimit != nil { return pacing != nil }
        return pacing != nil || bedrockConcurrency == nil
    }

    /// Weekly-limit hold the engine reports on OpenRouter. `ok` and
    /// `nearLimit` are not holds; dispatch still takes precedence when present.
    var openrouterBudgetHold: OpenRouterWeeklyBudgetStatus? {
        guard let openrouterBudget,
              openrouterBudget.state == .limitReached || openrouterBudget.state == .unavailable
        else { return nil }
        return openrouterBudget
    }

    private static let presetCaps = [1, 2, 4, 6, 8, 12, 16]

    var summaryWindow: DriverQuotaLimit? {
        guard case .reading(let reading) = entry.outcome else { return nil }
        if let binding = reading.bindingWindow(now: now, observedAtEpochS: entry.observedAtEpochS) {
            return binding
        }
        let group = pacing?.groups.min {
            $0.cap == $1.cap ? $0.remainingBps < $1.remainingBps : $0.cap < $1.cap
        }
        if let group, let window = reading.displayWindows.first(where: { $0.id == group.id }) {
            return window
        }
        let applicable = reading.displayWindows.filter(\.appliesToDispatch)
        return (applicable.isEmpty ? reading.displayWindows : applicable).max {
            $0.reading.usedPercent < $1.reading.usedPercent
        }
    }

    var inlineWeeklyWindows: [DriverQuotaLimit] {
        guard case .reading(let reading) = entry.outcome else { return [] }
        let summaryId = summaryWindow?.id
        return reading.displayWindows.filter { $0.reading.window == .weekly && $0.id != summaryId }
    }

    var disclosureWindows: [DriverQuotaLimit] {
        guard case .reading(let reading) = entry.outcome else { return [] }
        let summaryId = summaryWindow?.id
        return reading.displayWindows.filter { $0.reading.window != .weekly && $0.id != summaryId }
    }

    var pauseUntil: Int? {
        if let dispatch, dispatch.state.holdsDispatch {
            return dispatch.untilEpochS
        }
        guard let budget = openrouterBudgetHold,
              budget.state == .limitReached,
              budget.limitUsd != 0
        else { return nil }
        return budget.resetsAtEpochS
    }

    /// A dispatch hold that says something the spend status does not:
    /// credentials, a CLI or provider refusal. The engine's own Bedrock budget
    /// hold repeats the budget reason and is left to the spend status. Digits
    /// are ignored because spend moves between the two snapshots.
    var providerHold: DriverDispatchStatus? {
        guard let dispatch, dispatch.state.holdsDispatch else { return nil }
        if dispatch.state == .billingLimit, let reason = spendLimit?.reason,
           dispatch.explanation.filter({ !$0.isNumber }) == reason.filter({ !$0.isNumber }) {
            return nil
        }
        return dispatch
    }

    var statusIsHold: Bool {
        dispatch?.state.holdsDispatch == true || openrouterBudgetHold != nil
    }

    var statusText: String {
        if let providerHold {
            return dispatchStatusText(providerHold)
        }
        if let spendLimit {
            return spendLimit.state.label
        }
        if let budget = openrouterBudgetHold {
            return budget.state == .limitReached ? "Paused by weekly limit" : "Paused"
        }
        switch entry.outcome {
        case .unavailable(let kind, _):
            return kind.shortLabel
        case .notTracked:
            return entry.outcome.headline(checking: checking)
        case .pending, .reading:
            if let dispatch { return dispatchStatusText(dispatch) }
            if pacing?.cap == 0 { return "Paused" }
            if pacing?.cap != nil { return "Paced" }
            if case .pending = entry.outcome { return "—" }
            return "OK"
        }
    }

    var statusColor: Color {
        if providerHold == nil, let spendLimit { return spendLimit.state.color }
        return statusIsHold ? .orange : .secondary
    }

    private func dispatchStatusText(_ dispatch: DriverDispatchStatus) -> String {
        switch dispatch.state {
        case .available:
            return "OK"
        case .runningOnCredits:
            return "Running on credits"
        case .waitingForFreshCredits:
            return "Waiting for a fresh credit check"
        case .quotaHeld, .pacingHeld, .unknown:
            if let until = dispatch.untilEpochS, until > Int(now.timeIntervalSince1970) {
                return "Paused until \(timeText(until))"
            }
            return "Paused"
        case .providerRefusal, .billingLimit:
            return "Paused by provider"
        case .credentials:
            return entry.driver == "openrouter" ? "No API key" : "Not signed in"
        case .cliAdmission:
            return "CLI refused"
        case .paced:
            return "Paced"
        }
    }

    var workersText: String {
        guard let pacing else { return "Workers unknown" }
        return pacing.cap.map { "\(pacing.activeWorkers) of \($0) workers" } ?? "No cap"
    }

    var explanation: String {
        if let dispatch { return dispatch.explanation }
        if let reason = openrouterBudgetHold?.reason, !reason.isEmpty { return reason }
        if let cap = pacing?.cap {
            return "Up to \(cap) workers can run at once. Additional work waits for capacity or goes to other eligible drivers."
        }
        return "No worker cap is currently applied. Provider limits and routing rules still apply."
    }

    /// `explanation` as shown: the engine writes instants as RFC 3339, which
    /// this localizes for the viewer.
    var explanationProse: FriendlyDateProse {
        FriendlyDateProse.engine(explanation, now: now)
    }

    private func timeText(_ epoch: Int) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(epoch))
        return DriverQuotaReading.formattedResetInstant(date, now: now)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Circle()
                    .fill(DriverSlug(rawValue: entry.driver)?.tint ?? .secondary)
                    .frame(width: 8, height: 8)
                Text(entry.displayName).font(.body.weight(.medium))
                Text(statusText)
                    .help(DriverQuotaReading.absoluteResetInstant(pauseUntil) ?? statusText)
                    .foregroundStyle(statusColor)
                Spacer(minLength: 4)
                if checking {
                    ProgressView().controlSize(.small)
                }
                if showsWorkersText {
                    Text(workersText).monospacedDigit()
                }
                overrideMenu
                if case .unavailable = entry.outcome, let retry {
                    Button("Retry", action: retry)
                        .disabled(checking)
                        .accessibilityLabel("Retry \(entry.displayName) quota check")
                }
            }
            .font(.caption)
            if case .reading(let reading) = entry.outcome {
                if let summary = creditSummary {
                    Text(summary).font(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let reason = reading.currentDisplayReason(now: now, observedAtEpochS: entry.observedAtEpochS) {
                    Text(reason).font(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if reading.displayOnlyReason == nil && !reading.displayWindows.contains(where: { $0.appliesToDispatch }) {
                    Text("Quota not reported for models Boss uses")
                        .font(.caption).foregroundStyle(.orange)
                }
                if let window = summaryWindow { limitView(window) }
                ForEach(inlineWeeklyWindows) { window in limitView(window) }
                if !disclosureWindows.isEmpty {
                    DisclosureGroup("All limits") {
                        ForEach(disclosureWindows) { window in limitView(window) }
                    }
                    .disclosureGroupStyle(.fullRow)
                    .font(.caption)
                }
            }
            if case .unavailable(_, let reason) = entry.outcome {
                Text("\(reason) · tried \(observedText)")
                    .font(.caption).foregroundStyle(.orange)
                    .help(FriendlyDate.absolute(epochSeconds: entry.observedAtEpochS) ?? "")
            }
            if let spendLimit {
                spendLimitView(spendLimit)
                if providerHold != nil {
                    explanationView
                        .font(.caption).foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            if let bedrockConcurrency {
                Text(bedrockConcurrency.summary)
                    .font(.caption).monospacedDigit()
                    .fixedSize(horizontal: false, vertical: true)
                if bedrockConcurrency.isThrottleCurrent(now: now) {
                    lastSignalView(bedrockConcurrency)
                        .font(.caption).foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            DisclosureGroup("Details") {
                VStack(alignment: .leading, spacing: 6) {
                    if let spendLimit {
                        if let cached = spendLimit.cachedDetail {
                            Text(cached)
                        }
                        if let note = spendLimit.missingTokenDataNote {
                            Text(note)
                        }
                    }
                    if let note = bedrockConcurrency?.limitNote {
                        Text(note)
                    }
                    if let concurrency = bedrockConcurrency {
                        if !concurrency.isThrottleCurrent(now: now) {
                            lastSignalView(concurrency)
                        }
                        if concurrency.adaptiveEnabled, let line = concurrency.progressLine {
                            Text(line)
                        }
                    }
                    if spendLimit == nil && (dispatch != nil || pacing != nil || openrouterBudgetHold != nil) {
                        explanationView
                    }
                    if let pacing {
                        Text("\(pacing.activeWorkers) active workers · \(pacing.overrideMode.menuButtonLabel)")
                        if let history = pacing.measuredHistoryLine {
                            Text(history.replacingOccurrences(of: "tok/worker-h", with: "tokens per worker-hour")
                                .replacingOccurrences(of: "req/worker-h", with: "requests per worker-hour"))
                        }
                        DisclosureGroup("Calculation") {
                            Text(pacing.reason)
                            ForEach(pacing.groups) { group in
                                Text(group.summaryLine)
                                Text(group.reason)
                            }
                        }
                        .disclosureGroupStyle(.fullRow)
                    }
                    if case .reading(let reading) = entry.outcome {
                        Text("Read \(observedText) · \(reading.source)")
                            .help(FriendlyDate.absolute(epochSeconds: entry.observedAtEpochS) ?? "")
                        if let reason = reading.currentDisplayReason(now: now, observedAtEpochS: entry.observedAtEpochS) {
                            Text(reason)
                        }
                        if !reading.displayWindows.contains(where: \.appliesToDispatch) {
                            Text("Quota not reported for models Boss uses")
                        }
                    } else if case .pending = entry.outcome {
                        Text("No quota reading yet")
                    }
                }
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            }
            .disclosureGroupStyle(.fullRow)
            .font(.caption)
        }
        .padding(.vertical, 4)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(entry.displayName) quota")
        .accessibilityValue(accessibilityValue)
    }

    private func limitView(_ window: DriverQuotaLimit) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("\(window.title): \(window.reading.usedPercentText) used\(detailLine(for: window.reading).map { ", \($0)" } ?? "")")
                .font(.caption).foregroundStyle(.secondary)
                .help(DriverQuotaReading.absoluteResetInstant(window.reading.resetsAtEpochS) ?? window.reading.resetsAtText ?? "Reset time not reported")
            DriverQuotaBar(usedPercent: window.reading.usedPercent)
            if !window.appliesToDispatch {
                Text("Not used by Boss").font(.caption).foregroundStyle(.secondary)
            } else if window.exhausted(now: now), window.reading.resetsAtEpochS == nil {
                Text("Awaiting recheck").font(.caption).foregroundStyle(.secondary)
            }
        }.padding(.vertical, 2)
    }

    private var explanationView: some View {
        let prose = explanationProse
        return Text(prose.text)
            .help(DriverQuotaReading.absoluteResetInstant(pauseUntil)
                ?? (prose.help.isEmpty ? prose.text : prose.help))
    }

    @ViewBuilder private func lastSignalView(_ concurrency: BedrockConcurrencyLimit) -> some View {
        if let line = concurrency.lastSignalLine(now: now) {
            Text(line)
                .help(FriendlyDate.absolute(epochSeconds: concurrency.lastSignalEpochS) ?? "")
        }
    }

    private func spendLimitView(_ spend: DriverSpendLimit) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(spend.line(now: now))
                .font(.caption).foregroundStyle(.secondary)
                .help(DriverQuotaReading.absoluteResetInstant(spend.resetsAtEpochS) ?? "")
            if spend.showsBar {
                DriverQuotaBar(usedPercent: spend.barPercent, tint: spend.state.barColor)
            }
            if let tokens = spend.tokenLine {
                Text(tokens)
                    .font(.caption).foregroundStyle(.secondary)
            }
            if spend.state == .limitReached || spend.state == .unavailable,
               let reason = spend.reason, !reason.isEmpty {
                EngineText(reason)
                    .font(.caption)
                    .foregroundStyle(spend.state == .unavailable ? .red : .secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.vertical, 2)
    }

    @ViewBuilder private var overrideMenu: some View {
        if let pacing, let onSelectOverride {
            Menu(pacing.overrideMode.menuButtonLabel) {
                Button("Automatic") { onSelectOverride(.auto) }
                Divider()
                ForEach(Self.presetCaps, id: \.self) { count in
                    Button("Cap at \(count) workers") { onSelectOverride(.cap(maxWorkers: count)) }
                }
                Divider()
                Button("Disable concurrency cap") { onSelectOverride(.disabled) }
            }
            .controlSize(.mini)
            .fixedSize()
        }
    }

    /// Reset clause, when the provider gave one, plus a freshness note only
    /// when this row is genuinely stale in absolute terms (see
    /// `DriverQuotaSection.staleThreshold`). How the figure was obtained is
    /// implementation detail and is not shown here; the panel's single
    /// "Checked …" line at the bottom already covers the common case.
    /// `nil` when there is nothing to say beyond the reset clause itself.
    func detailLine(for reading: DriverQuotaReading) -> String? {
        var parts: [String] = []
        if let resets = reading.resetsText(now: now) { parts.append(resets) }
        if isStale { parts.append("read \(observedText)") }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    /// This row's reading is older than `DriverQuotaSection.staleThreshold`
    /// measured against wall-clock `now` — the one case where a per-row
    /// freshness note earns its place, because it names a reading the engine
    /// has stopped refreshing.
    private var isStale: Bool {
        Self.isStale(observedAtEpochS: entry.observedAtEpochS, now: now)
    }

    /// Testable, parameter-only form of the staleness check: `observedAtEpochS
    /// <= 0` (never observed) is never stale; otherwise stale when `now` is
    /// more than `threshold` past the observation.
    static func isStale(
        observedAtEpochS: Int,
        now: Date,
        threshold: TimeInterval = DriverQuotaSection.staleThreshold
    ) -> Bool {
        guard observedAtEpochS > 0 else { return false }
        let age = now.timeIntervalSince1970 - TimeInterval(observedAtEpochS)
        return age > threshold
    }

    private var observedText: String {
        guard entry.observedAtEpochS > 0 else { return "never" }
        let age = Int(now.timeIntervalSince1970) - entry.observedAtEpochS
        return DriverQuotaSnapshot.ageText(seconds: age)
    }

    var creditSummary: String? {
        guard case .reading(let reading) = entry.outcome, let credits = reading.credits,
              credits.hasUsefulInformation else { return nil }
        if entry.driver == "claude", credits.claude != nil { return credits.summary }
        if entry.driver == "codex", credits.codex != nil { return credits.summary }
        if ["agy", "agy-3p"].contains(entry.driver) { return credits.summary }
        return nil
    }

    var accessibilityValue: String {
        let pacingClause = pacing.map { "; concurrency \($0.capBadgeText), \($0.reason)" } ?? ""
        switch entry.outcome {
        case .reading(let reading):
            let windows = reading.displayWindows.map { "\($0.title): \($0.reading.usedPercentText) used, \($0.reading.resetsText(now: now) ?? "reset not reported")" }.joined(separator: "; ")
            let blocked = dispatch?.state.holdsDispatch == true ? "\(explanationProse.text) " : ""
            let note = reading.currentDisplayReason(now: now, observedAtEpochS: entry.observedAtEpochS).map { "\($0) " } ?? ""
            let creditClause = creditSummary.map { "; \($0)" } ?? ""
            return "\(note)\(blocked)\(windows)\(creditClause), read \(observedText)\(pacingClause)"
        case .unavailable(let kind, let reason):
            return "unavailable: \(kind.shortLabel), \(reason)\(pacingClause)"
        case .pending, .notTracked:
            let concurrencyClause = bedrockConcurrency.map { concurrency in
                let progress = concurrency.adaptiveEnabled ? concurrency.progressLine : nil
                let details = [concurrency.limitNote, concurrency.lastSignalLine(now: now), progress]
                    .compactMap { $0 }
                return "; " + ([concurrency.summary] + details).joined(separator: "; ")
            } ?? ""
            if let spend = spendLimit {
                var parts = ["\(spend.state.label): \(spend.line(now: now))"]
                if let tokens = spend.tokenLine { parts.append(tokens) }
                if let cached = spend.cachedDetail { parts.append(cached) }
                if let note = spend.missingTokenDataNote { parts.append(note) }
                if spend.state == .limitReached || spend.state == .unavailable,
                   let reason = spend.reason, !reason.isEmpty {
                    parts.append(FriendlyDateProse.engine(reason, now: now).text)
                }
                if providerHold != nil {
                    parts.insert("\(statusText); \(explanationProse.text)", at: 0)
                }
                return parts.joined(separator: "; ") + concurrencyClause + pacingClause
            }
            let blocked = statusIsHold ? "\(statusText); \(explanationProse.text) " : ""
            return "\(blocked)\(entry.outcome.headline(checking: checking))\(concurrencyClause)\(pacingClause)"
        }
    }
}

extension EngineClient {
    func sendSetDriverPacingOverride(driver: String, mode: DriverPacingOverride) {
        sendLine([
            "type": "set_driver_pacing_override",
            "driver": driver,
            "override_mode": mode.wireDictionary,
        ])
    }
}

extension ChatViewModel {
    func setDriverPacingOverride(driver: String, _ mode: DriverPacingOverride) {
        let applyOverride = { (statuses: inout [DriverPacingStatus]) in
            guard let index = statuses.firstIndex(where: { $0.driver == driver }) else { return }
            statuses[index].overrideMode = mode
            switch mode {
            case .cap(let maxWorkers):
                statuses[index].cap = maxWorkers
            case .disabled:
                statuses[index].cap = nil
            case .auto:
                break
            }
        }
        applyOverride(&driverEffectiveRouting.pacing)
        applyOverride(&driverQuota.pacing)
        engine.sendSetDriverPacingOverride(driver: driver, mode: mode)
    }
}

/// Usage rendered as a proportional bar.
///
/// Only ever drawn for a real reading, so an empty track unambiguously means
/// "0% used" and never "we could not tell" — the failure case never reaches
/// this view.
private struct DriverQuotaBar: View {
    let usedPercent: Double
    var tint: Color = .accentColor

    var body: some View {
        GeometryReader { geo in
            ZStack(alignment: .leading) {
                RoundedRectangle(cornerRadius: 3)
                    .fill(Color.secondary.opacity(0.2))
                RoundedRectangle(cornerRadius: 3)
                    .fill(tint)
                    .frame(width: geo.size.width * CGFloat(min(max(usedPercent, 0), 100)) / 100)
            }
        }
        .frame(height: 6)
        .accessibilityHidden(true)
    }
}
