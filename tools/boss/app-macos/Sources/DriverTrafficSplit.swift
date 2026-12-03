import Foundation

/// The four drivers global traffic allocation distributes eligible dispatch
/// between, in the order they occupy the engine's `[0, 100)` bucket line
/// (`codex | claude | grok | agy`, low to high — see the engine's
/// `work::driver_allocation`). The Settings bar and stepper list render in
/// this order so the on-screen bar reads left to right as the same line the
/// engine compares its hash against.
enum DriverSlug: String, CaseIterable, Sendable {
    case codex
    case claude
    case grok
    case agy

    var displayName: String {
        switch self {
        case .codex: return "Codex"
        case .claude: return "Claude"
        case .grok: return "Grok"
        case .agy: return "Antigravity"
        }
    }
}

/// Mirror of the engine's `DriverTrafficSplit`: four whole-percentage shares
/// that must sum to exactly 100.
///
/// The engine *rejects* a split that does not sum to 100 rather than repairing
/// it, so the UI's job is to make an invalid split unreachable in the first
/// place. That is what `adjusting(_:to:)` is for: the operator edits one
/// driver's share and the others absorb the difference, so the sum invariant
/// holds by construction at every intermediate step. There is no "apply"
/// button, no rejected intermediate, and every valid state — including any
/// one, two, or three drivers at zero — is reachable by repeated single-share
/// edits.
struct DriverTrafficSplit: Equatable, Sendable {
    var grok: Int
    var claude: Int
    var codex: Int
    var agy: Int

    /// The engine's default and the behaviour-preserving state: everything on
    /// `claude` (the engine's default driver), nothing on the other drivers.
    /// A share of 0 is off for allocated work.
    static let engineDefault = DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0)

    var total: Int { grok + claude + codex + agy }

    var isValid: Bool {
        DriverSlug.allCases.allSatisfy { (0...100).contains(share(for: $0)) } && total == 100
    }

    func share(for driver: DriverSlug) -> Int {
        switch driver {
        case .codex: return codex
        case .claude: return claude
        case .grok: return grok
        case .agy: return agy
        }
    }

    private func settingShare(_ value: Int, for driver: DriverSlug) -> DriverTrafficSplit {
        var next = self
        switch driver {
        case .codex: next.codex = value
        case .claude: next.claude = value
        case .grok: next.grok = value
        case .agy: next.agy = value
        }
        return next
    }

    /// Which drivers give way when `driver`'s share moves, in priority order.
    ///
    /// `claude` is first for the other three because it is the engine's default
    /// driver — the safest place for traffic nobody has deliberately claimed,
    /// and therefore both the natural donor when a share is raised and the
    /// natural recipient when one is lowered. Lowering `claude` itself has to
    /// go somewhere, and it goes to `codex` before `grok` or `agy`: Grok and
    /// Antigravity receive traffic only when their shares are explicitly increased.
    private static func donors(for driver: DriverSlug) -> [DriverSlug] {
        [.claude, .codex, .grok, .agy].filter { $0 != driver }
    }

    /// This split with `driver` set to `value`, the difference taken from (or
    /// given back to) the other three in `donors(for:)` order. The result always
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

    /// Decode the nested four-share object. Missing or invalid shares
    /// return `nil` so a partial payload cannot look like a real 0%.
    static func decode(_ raw: [String: Any]) -> DriverTrafficSplit? {
        guard let grok = raw["grok"] as? Int,
              let claude = raw["claude"] as? Int,
              let codex = raw["codex"] as? Int,
              let agy = raw["agy"] as? Int else {
            return nil
        }
        let decoded = DriverTrafficSplit(grok: grok, claude: claude, codex: codex, agy: agy)
        return decoded.isValid ? decoded : nil
    }
}

/// Operator override for a driver's short-window concurrency pacing cap.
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

/// Additive routing snapshot on `driver_traffic_split_result`. Older
/// payloads omit these fields; `empty` is that decode.
struct DriverEffectiveRouting: Equatable, Sendable {
    var effective: DriverTrafficSplit?
    var exclusions: [String]
    var allUnavailable: Bool
    var pacing: [DriverPacingStatus] = []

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
            pacing: rawPacing.compactMap(DriverPacingStatus.decode)
        )
    }
}
