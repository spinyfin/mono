import Foundation

/// The seven driver shares in global traffic allocation, in the order they
/// occupy the engine's `[0, 100)` bucket line
/// (`codex | claude | grok | agy | agy-3p | kiro | bedrock`, low to high — see the engine's
/// `work::driver_allocation`). The Settings bar and stepper list render in
/// this order so the on-screen bar reads left to right as the same line the
/// engine compares its hash against.
enum DriverSlug: String, CaseIterable, Sendable {
    case codex
    case claude
    case grok
    case agy
    case agy3p = "agy-3p"
    case kiro
    case bedrock

    var displayName: String {
        switch self {
        case .codex: return "Codex"
        case .claude: return "Claude"
        case .grok: return "Grok"
        case .agy: return "Antigravity"
        case .agy3p: return DriverRoutingLabels.agy3p
        case .kiro: return "Kiro"
        case .bedrock: return DriverRoutingLabels.bedrock
        }
    }
}

/// Mirror of the engine's `DriverTrafficSplit`: seven whole-percentage shares
/// that must sum to exactly 100.
///
/// The engine *rejects* a split that does not sum to 100 rather than repairing
/// it, so the UI's job is to make an invalid split unreachable in the first
/// place. That is what `adjusting(_:to:)` is for: the operator edits one
/// driver's share and the others absorb the difference, so the sum invariant
/// holds by construction at every intermediate step. There is no "apply"
/// button, no rejected intermediate, and every valid state — including any
/// up to six shares at zero — is reachable by repeated single-share
/// edits.
struct DriverTrafficSplit: Equatable, Sendable {
    var grok: Int
    var claude: Int
    var codex: Int
    var agy: Int
    var agy3p: Int = 0
    var kiro: Int = 0
    var bedrock: Int = 0

    /// The engine's default and the behaviour-preserving state: everything on
    /// `claude` (the engine's default driver), nothing on the other drivers.
    /// A share of 0 is off for allocated work.
    static let engineDefault = DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0)

    var total: Int { grok + claude + codex + agy + agy3p + kiro + bedrock }

    var isValid: Bool {
        DriverSlug.allCases.allSatisfy { (0...100).contains(share(for: $0)) } && total == 100
    }

    func share(for driver: DriverSlug) -> Int {
        switch driver {
        case .codex: return codex
        case .claude: return claude
        case .grok: return grok
        case .agy: return agy
        case .agy3p: return agy3p
        case .kiro: return kiro
        case .bedrock: return bedrock
        }
    }

    private func settingShare(_ value: Int, for driver: DriverSlug) -> DriverTrafficSplit {
        var next = self
        switch driver {
        case .codex: next.codex = value
        case .claude: next.claude = value
        case .grok: next.grok = value
        case .agy: next.agy = value
        case .agy3p: next.agy3p = value
        case .kiro: next.kiro = value
        case .bedrock: next.bedrock = value
        }
        return next
    }

    /// Which drivers give way when `driver`'s share moves, in priority order.
    ///
    /// `claude` is first for the other six because it is the engine's default
    /// driver — the safest place for traffic nobody has deliberately claimed,
    /// and therefore both the natural donor when a share is raised and the
    /// natural recipient when one is lowered. Lowering `claude` itself has to
    /// go somewhere, and it goes to `codex` before `grok`, `agy`, or `agy-3p`:
    /// Grok, both Antigravity shares, Kiro, and Bedrock receive traffic only when explicitly increased.
    private static func donors(for driver: DriverSlug) -> [DriverSlug] {
        [.claude, .codex, .grok, .agy, .agy3p, .kiro, .bedrock].filter { $0 != driver }
    }

    /// This split with `driver` set to `value`, the difference taken from (or
    /// given back to) the other six in `donors(for:)` order. The result always
    /// sums to 100, so it can always be sent to the engine as-is.
    ///
    /// Raising a share drains the donors in order, each only as far as zero.
    /// Because the shares already sum to 100, the donors between them always
    /// hold exactly enough to cover any target up to 100 — a raise never
    /// falls short and never needs clamping. Lowering hands the whole surplus
    /// to the first donor.
    func adjusting(_ driver: DriverSlug, to value: Int) -> DriverTrafficSplit {
        let target = min(max(value, 0), 100)
        var delta = target - share(for: driver)
        guard delta != 0 else { return self }
        var next = settingShare(target, for: driver)
        let donors = Self.donors(for: driver)
        if delta > 0 {
            for donor in donors where delta > 0 {
                let taken = min(delta, next.share(for: donor))
                next = next.settingShare(next.share(for: donor) - taken, for: donor)
                delta -= taken
            }
        } else if let recipient = donors.first {
            next = next.settingShare(next.share(for: recipient) - delta, for: recipient)
        }
        return next
    }

    /// Decode the nested seven-share object. Missing `agy-3p`, `kiro`, and `bedrock` shares
    /// default to 0 so stored older payloads still decode. Missing or invalid original
    /// shares return `nil` so a partial payload cannot look like a real 0%.
    static func decode(_ raw: [String: Any]) -> DriverTrafficSplit? {
        guard let grok = raw["grok"] as? Int,
              let claude = raw["claude"] as? Int,
              let codex = raw["codex"] as? Int,
              let agy = raw["agy"] as? Int else {
            return nil
        }
        let agy3p: Int
        if let value = raw["agy-3p"] {
            guard let parsed = value as? Int else { return nil }
            agy3p = parsed
        } else {
            agy3p = 0
        }
        let kiro: Int
        if let value = raw["kiro"] {
            guard let parsed = value as? Int else { return nil }
            kiro = parsed
        } else {
            kiro = 0
        }
        let bedrock: Int
        if let value = raw["bedrock"] {
            guard let parsed = value as? Int else { return nil }
            bedrock = parsed
        } else {
            bedrock = 0
        }
        let decoded = DriverTrafficSplit(grok: grok, claude: claude, codex: codex, agy: agy, agy3p: agy3p, kiro: kiro, bedrock: bedrock)
        return decoded.isValid ? decoded : nil
    }
}

/// Manual override for a driver's short-window concurrency pacing cap.
enum DriverPacingOverride: Equatable, Sendable {
    case auto
    case disabled
    case cap(maxWorkers: Int)

    var wireDictionary: [String: Any] {
        switch self {
        case .auto:
            return ["mode": "auto"]
        case .disabled:
            return ["mode": "disabled"]
        case .cap(let maxWorkers):
            return ["mode": "cap", "max_workers": maxWorkers]
        }
    }

    var menuButtonLabel: String {
        switch self {
        case .auto: return "Auto"
        case .disabled: return "Cap off"
        case .cap(let maxWorkers): return "Override: \(maxWorkers)"
        }
    }

    static func decode(_ raw: [String: Any]?) -> DriverPacingOverride {
        guard let raw else { return .auto }
        switch raw["mode"] as? String {
        case "disabled":
            return .disabled
        case "cap":
            let maxWorkers = (raw["max_workers"] as? NSNumber)?.intValue ?? 1
            return .cap(maxWorkers: max(1, maxWorkers))
        default:
            return .auto
        }
    }
}

/// Pacing evaluation for one dispatchable short window (or model group) on a driver.
struct DriverModelGroupPacing: Equatable, Sendable, Identifiable {
    var id: String
    var label: String
    var modelGroup: String?
    var windowMinutes: Int
    var remainingBps: Int
    var remainingSecs: Int
    var resetsAtEpochS: Int?
    var resumeAtEpochS: Int?
    var activeWorkers: Int
    var cap: Int
    var burnBpsPerWorkerHour: Int
    var reason: String

    var summaryLine: String {
        let name = modelGroup ?? label
        return "\(name): cap \(cap) · \(activeWorkers) active"
    }

    static func decode(_ raw: [String: Any]) -> DriverModelGroupPacing? {
        guard let id = raw["id"] as? String, !id.isEmpty,
              let label = raw["label"] as? String,
              let cap = (raw["cap"] as? NSNumber)?.intValue,
              let reason = raw["reason"] as? String else {
            return nil
        }
        return DriverModelGroupPacing(
            id: id,
            label: label,
            modelGroup: raw["model_group"] as? String,
            windowMinutes: (raw["window_minutes"] as? NSNumber)?.intValue ?? 300,
            remainingBps: (raw["remaining_bps"] as? NSNumber)?.intValue ?? 0,
            remainingSecs: (raw["remaining_secs"] as? NSNumber)?.intValue ?? 0,
            resetsAtEpochS: (raw["resets_at_epoch_s"] as? NSNumber)?.intValue,
            resumeAtEpochS: (raw["resume_at_epoch_s"] as? NSNumber)?.intValue,
            activeWorkers: (raw["active_workers"] as? NSNumber)?.intValue ?? 0,
            cap: cap,
            burnBpsPerWorkerHour: (raw["burn_bps_per_worker_hour"] as? NSNumber)?.intValue ?? 0,
            reason: reason
        )
    }
}

/// Current short-window concurrency pacing cap and explanation for one driver.
struct DriverPacingStatus: Equatable, Sendable, Identifiable {
    var driver: String
    var cap: Int?
    var activeWorkers: Int
    var overrideMode: DriverPacingOverride = .auto
    var reason: String
    var groups: [DriverModelGroupPacing] = []
    var tokensPerWorkerHour: Int?
    var requestsPerWorkerHourTenths: Int?
    var measuredRuns: Int = 0

    var id: String { driver }

    var capBadgeText: String {
        switch (cap, overrideMode) {
        case (.some(let cap), .cap):
            return "Cap \(cap) · \(activeWorkers) active (override)"
        case (.some(let cap), _):
            return "Cap \(cap) · \(activeWorkers) active"
        case (.none, .disabled):
            return "Uncapped · \(activeWorkers) active (override)"
        case (.none, _):
            return "Uncapped · \(activeWorkers) active"
        }
    }

    var isAtOrOverCap: Bool {
        guard let cap else { return false }
        return cap == 0 || activeWorkers >= cap
    }

    var measuredHistoryLine: String? {
        guard measuredRuns > 0 else { return nil }
        var metrics: [String] = []
        if let tokens = tokensPerWorkerHour {
            metrics.append("\(Self.compactTokens(tokens)) tok/worker-h")
        }
        if let tenths = requestsPerWorkerHourTenths {
            metrics.append(String(format: "%.1f req/worker-h", Double(tenths) / 10.0))
        }
        guard !metrics.isEmpty else { return nil }
        return "Run history (\(measuredRuns) \(measuredRuns == 1 ? "run" : "runs")): \(metrics.joined(separator: " · "))"
    }

    private static func compactTokens(_ tokens: Int) -> String {
        if tokens >= 1_000_000 {
            return String(format: "%.1fM", Double(tokens) / 1_000_000.0)
        }
        if tokens >= 1_000 {
            return String(format: "%.0fk", Double(tokens) / 1_000.0)
        }
        return "\(tokens)"
    }

    static func decode(_ raw: [String: Any]) -> DriverPacingStatus? {
        guard let driver = raw["driver"] as? String, !driver.isEmpty,
              let reason = raw["reason"] as? String else {
            return nil
        }
        let rawGroups = raw["groups"] as? [[String: Any]] ?? []
        return DriverPacingStatus(
            driver: driver,
            cap: (raw["cap"] as? NSNumber)?.intValue,
            activeWorkers: (raw["active_workers"] as? NSNumber)?.intValue ?? 0,
            overrideMode: DriverPacingOverride.decode(raw["override_mode"] as? [String: Any]),
            reason: reason,
            groups: rawGroups.compactMap(DriverModelGroupPacing.decode),
            tokensPerWorkerHour: (raw["tokens_per_worker_hour"] as? NSNumber)?.intValue,
            requestsPerWorkerHourTenths: (raw["requests_per_worker_hour_tenths"] as? NSNumber)?.intValue,
            measuredRuns: (raw["measured_runs"] as? NSNumber)?.intValue ?? 0
        )
    }
}

/// Live Bedrock concurrency cap on `driver_traffic_split_result`. Absent when
/// the `bedrock_concurrency_cap` kill switch is off, and from older engines.
struct BedrockConcurrencyLimit: Equatable, Sendable {
    var limit: Int
    var maxLimit: Int
    var occupancy: Int
    var adaptiveEnabled: Bool
    var lastSignalEpochS: Int? = nil
    var lastSignal: String? = nil
    var stepUpMinActiveSecs: UInt64? = nil
    var stepUpMinAdmittedRequests: UInt64? = nil
    var stepUpMaxThrottledBps: UInt64? = nil
    /// Step-up progress as the engine words it.
    var progressLine: String? = nil

    var isAtLimit: Bool { occupancy >= limit }

    /// `1 / 1 active`, plus where new work goes when the cap is full.
    var summary: String {
        let active = "\(occupancy) / \(limit) active"
        return isAtLimit ? "\(active) — overflow routed to eligible drivers" : active
    }

    /// How the enforced limit differs from the configured one, if it does.
    var limitNote: String? {
        if !adaptiveEnabled { return "Adaptive concurrency is off; the limit is fixed." }
        return maxLimit == limit ? nil : "Configured maximum: \(maxLimit)"
    }

    /// The last throttling storm or terminal 429, timed in local terms.
    func lastSignalLine(now: Date) -> String? {
        guard let lastSignal, !lastSignal.isEmpty else { return nil }
        let when = FriendlyDate.format(epochSeconds: lastSignalEpochS, now: now, includeTodayLabel: true)
            .map { " (\($0))" } ?? ""
        return "Last throttle signal\(when): \(lastSignal)"
    }

    static func decode(_ raw: [String: Any]) -> BedrockConcurrencyLimit? {
        guard let limit = (raw["limit"] as? NSNumber)?.intValue,
              let maxLimit = (raw["max_limit"] as? NSNumber)?.intValue,
              let occupancy = (raw["occupancy"] as? NSNumber)?.intValue,
              let adaptiveEnabled = (raw["adaptive_enabled"] as? NSNumber)?.boolValue else {
            return nil
        }
        return BedrockConcurrencyLimit(
            limit: limit,
            maxLimit: maxLimit,
            occupancy: occupancy,
            adaptiveEnabled: adaptiveEnabled,
            lastSignalEpochS: (raw["last_signal_epoch_s"] as? NSNumber)?.intValue,
            lastSignal: raw["last_signal"] as? String,
            stepUpMinActiveSecs: (raw["step_up_min_active_secs"] as? NSNumber)?.uint64Value,
            stepUpMinAdmittedRequests: (raw["step_up_min_admitted_requests"] as? NSNumber)?.uint64Value,
            stepUpMaxThrottledBps: (raw["step_up_max_throttled_bps"] as? NSNumber)?.uint64Value,
            progressLine: raw["progress_line"] as? String
        )
    }
}

/// The Bedrock maximum workers setting on `driver_traffic_split_result`: a
/// ceiling for the live limit, not the limit itself. Absent from older engines.
struct BedrockMaxWorkersSetting: Equatable, Sendable {
    var maxWorkers: Int
    /// The largest value the engine accepts.
    var upperBound: Int
    /// False while the `bedrock_concurrency_cap` kill switch is off.
    var capEnabled: Bool

    var range: ClosedRange<Int> { 1...max(upperBound, 1) }

    static func decode(_ raw: [String: Any]) -> BedrockMaxWorkersSetting? {
        guard let maxWorkers = (raw["max_workers"] as? NSNumber)?.intValue,
              let upperBound = (raw["upper_bound"] as? NSNumber)?.intValue,
              let capEnabled = (raw["cap_enabled"] as? NSNumber)?.boolValue else {
            return nil
        }
        return BedrockMaxWorkersSetting(maxWorkers: maxWorkers, upperBound: upperBound, capEnabled: capEnabled)
    }
}

/// How Bedrock takes work, on `driver_traffic_split_result`: its share of the
/// split, or only what exhausted subscriptions cannot. Absent from older
/// engines.
struct BedrockRoutingSetting: Equatable, Sendable {
    enum Mode: String, CaseIterable, Sendable {
        case shareOfSplit = "share_of_split"
        case overflowOnly = "overflow_only"

        var title: String {
            switch self {
            case .shareOfSplit: return "Share of split"
            case .overflowOnly: return "Overflow only"
            }
        }
    }

    var mode: Mode
    /// False while the `bedrock_subscription_overflow` kill switch is off.
    var overflowEnabled: Bool

    /// What the chosen mode does right now.
    var note: String {
        guard overflowEnabled else {
            return "The bedrock_subscription_overflow flag is off, so Bedrock follows its share of the split whichever mode is stored."
        }
        switch mode {
        case .shareOfSplit:
            return "Bedrock takes its share of the split."
        case .overflowOnly:
            return "Bedrock's share is ignored. It takes routine work (standard reasoning, trivial to medium effort) only when every subscription that could run it is out of quota, credits included. A subscription that is only busy does not count."
        }
    }

    static func decode(_ raw: [String: Any]) -> BedrockRoutingSetting? {
        guard let mode = (raw["mode"] as? String).flatMap(Mode.init(rawValue:)),
              let overflowEnabled = (raw["overflow_enabled"] as? NSNumber)?.boolValue else {
            return nil
        }
        return BedrockRoutingSetting(mode: mode, overflowEnabled: overflowEnabled)
    }
}

/// Monthly Bedrock dollar limit and estimated spend snapshot on
/// `driver_traffic_split_result`. Figures are estimates at API list price,
/// never the AWS bill.
enum BedrockBudgetState: String, Equatable, Sendable {
    case ok
    case nearLimit = "near_limit"
    case limitReached = "limit_reached"
    case unavailable
}

struct BedrockMonthlyBudgetStatus: Equatable, Sendable {
    var monthKey: String
    var limitUsd: Int?
    var spentMicrousd: Int?
    var spendIncomplete: Bool = false
    var state: BedrockBudgetState
    var held: Bool
    var reason: String? = nil
    var resetsAtEpochS: Int
    var unmeasuredRuns: Int = 0
    var unpricedModels: [String] = []
    var legacyAttributedRuns: Int = 0

    static func formatMicrousd(_ microusd: Int) -> String {
        let negative = microusd < 0
        let absValue = abs(microusd)
        let cents = (absValue + 9_999) / 10_000
        let dollars = cents / 100
        let rem = String(format: "%02d", cents % 100)
        return negative ? "-$\(dollars).\(rem)" : "$\(dollars).\(rem)"
    }

    var summary: String {
        let spend: String
        if let spentMicrousd {
            spend = spendIncomplete
                ? "at least \(Self.formatMicrousd(spentMicrousd))"
                : Self.formatMicrousd(spentMicrousd)
        } else {
            spend = "unavailable"
        }
        let limit = limitUsd.map { "$\($0).00" } ?? "unreadable"
        let suffix: String
        switch state {
        case .ok: suffix = ""
        case .nearLimit: suffix = " — near limit"
        case .limitReached: suffix = " — held (limit reached)"
        case .unavailable: suffix = " — held (spend unavailable)"
        }
        return "\(spend) / \(limit) this month (estimate at list price, not the AWS bill)\(suffix)"
    }

    static func decode(_ raw: [String: Any]) -> BedrockMonthlyBudgetStatus? {
        guard let monthKey = raw["month_key"] as? String,
              let stateRaw = raw["state"] as? String,
              let state = BedrockBudgetState(rawValue: stateRaw),
              let held = (raw["held"] as? NSNumber)?.boolValue,
              let resetsAtEpochS = (raw["resets_at_epoch_s"] as? NSNumber)?.intValue else {
            return nil
        }
        return BedrockMonthlyBudgetStatus(
            monthKey: monthKey,
            limitUsd: (raw["limit_usd"] as? NSNumber)?.intValue,
            spentMicrousd: (raw["spent_microusd"] as? NSNumber)?.intValue,
            spendIncomplete: (raw["spend_incomplete"] as? NSNumber)?.boolValue ?? false,
            state: state,
            held: held,
            reason: raw["reason"] as? String,
            resetsAtEpochS: resetsAtEpochS,
            unmeasuredRuns: (raw["unmeasured_runs"] as? NSNumber)?.intValue ?? 0,
            unpricedModels: raw["unpriced_models"] as? [String] ?? [],
            legacyAttributedRuns: (raw["legacy_attributed_runs"] as? NSNumber)?.intValue ?? 0
        )
    }
}

/// Additive routing snapshot on `driver_traffic_split_result`. Older
/// payloads omit these fields; `empty` is that decode.
struct DriverEffectiveRouting: Equatable, Sendable {
    var effective: DriverTrafficSplit?
    var exclusions: [String]
    var allUnavailable: Bool
    var pacing: [DriverPacingStatus] = []
    var bedrockConcurrency: BedrockConcurrencyLimit? = nil
    var bedrockMaxWorkers: BedrockMaxWorkersSetting? = nil
    var bedrockBudget: BedrockMonthlyBudgetStatus? = nil
    var bedrockRouting: BedrockRoutingSetting? = nil

    static let empty = DriverEffectiveRouting(effective: nil, exclusions: [], allUnavailable: false, pacing: [])

    static func decode(from payload: [String: Any]) -> DriverEffectiveRouting {
        let effective = (payload["effective"] as? [String: Any]).flatMap(DriverTrafficSplit.decode)
        let exclusions = payload["exclusions"] as? [String] ?? []
        let allUnavailable = (payload["all_unavailable"] as? NSNumber)?.boolValue ?? false
        let rawPacing = payload["pacing"] as? [[String: Any]] ?? []
        return DriverEffectiveRouting(
            effective: effective,
            exclusions: exclusions,
            allUnavailable: allUnavailable,
            pacing: rawPacing.compactMap(DriverPacingStatus.decode),
            bedrockConcurrency: (payload["bedrock_concurrency"] as? [String: Any])
                .flatMap(BedrockConcurrencyLimit.decode),
            bedrockMaxWorkers: (payload["bedrock_max_workers"] as? [String: Any])
                .flatMap(BedrockMaxWorkersSetting.decode),
            bedrockBudget: (payload["bedrock_budget"] as? [String: Any])
                .flatMap(BedrockMonthlyBudgetStatus.decode),
            bedrockRouting: (payload["bedrock_routing"] as? [String: Any])
                .flatMap(BedrockRoutingSetting.decode)
        )
    }
}

/// Mirror of the engine's `ReviewDrivers`: the two distinct review-capable
/// drivers that run newly dispatched pre-merge two-reviewer code review
/// batches. Light single-reviewer batches resolve independently and ignore this
/// setting.
struct ReviewDrivers: Equatable, Sendable {
    enum Slot: Int, CaseIterable, Sendable {
        case first = 0
        case second = 1
    }

    var first: String
    var second: String

    /// The engine's default pre-merge reviewer pair (`claude` + `codex`).
    static let engineDefault = ReviewDrivers(first: "claude", second: "codex")

    var drivers: [String] { [first, second] }

    var isValid: Bool {
        !first.isEmpty && !second.isEmpty && first != second
    }

    func driver(for slot: Slot) -> String {
        switch slot {
        case .first: return first
        case .second: return second
        }
    }

    func otherDriver(for slot: Slot) -> String {
        switch slot {
        case .first: return second
        case .second: return first
        }
    }

    /// Eligible drivers that may occupy `slot` without duplicating the other
    /// slot, preserving the engine's eligible ordering.
    func availableOptions(for slot: Slot, eligible: [String]) -> [String] {
        let other = otherDriver(for: slot)
        return eligible.filter { $0 != other }
    }

    /// Options rendered inside the SwiftUI `Picker` for `slot`. Includes the
    /// slot's current value if `eligible` has not loaded yet so the picker
    /// always has a valid tag while disabled.
    func pickerOptions(for slot: Slot, eligible: [String]) -> [String] {
        let options = availableOptions(for: slot, eligible: eligible)
        let current = driver(for: slot)
        if options.contains(current) {
            return options
        }
        return [current] + options
    }

    /// Whether the UI can edit the pair given the engine's `eligible` roster.
    static func canEdit(eligible: [String]) -> Bool {
        Set(eligible).count >= 2
    }

    /// Return an updated pair with `slot` set to `driver`, or `nil` when
    /// `driver` is ineligible or duplicates the other slot.
    func setting(_ slot: Slot, to driver: String, eligible: [String]) -> ReviewDrivers? {
        guard eligible.contains(driver), driver != otherDriver(for: slot) else {
            return nil
        }
        switch slot {
        case .first: return ReviewDrivers(first: driver, second: second)
        case .second: return ReviewDrivers(first: first, second: driver)
        }
    }

    static func displayName(for slug: String) -> String {
        DriverSlug(rawValue: slug)?.displayName ?? slug
    }

    /// Decode the engine's `ReviewDrivers` wire object (`{"drivers": [a, b]}`).
    /// Returns `nil` when malformed or containing identical/empty entries.
    static func decode(_ raw: [String: Any]) -> ReviewDrivers? {
        guard let list = raw["drivers"] as? [String], list.count == 2 else {
            return nil
        }
        let decoded = ReviewDrivers(first: list[0], second: list[1])
        return decoded.isValid ? decoded : nil
    }
}
