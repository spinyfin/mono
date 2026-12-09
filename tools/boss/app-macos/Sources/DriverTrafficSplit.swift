import Foundation

/// The six driver shares in global traffic allocation, in the order they
/// occupy the engine's `[0, 100)` bucket line
/// (`codex | claude | grok | agy | agy-3p | kiro`, low to high — see the engine's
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

    var displayName: String {
        switch self {
        case .codex: return "Codex"
        case .claude: return "Claude"
        case .grok: return "Grok"
        case .agy: return "Antigravity"
        case .agy3p: return DriverRoutingLabels.agy3p
        case .kiro: return "Kiro"
        }
    }
}

/// Mirror of the engine's `DriverTrafficSplit`: six whole-percentage shares
/// that must sum to exactly 100.
///
/// The engine *rejects* a split that does not sum to 100 rather than repairing
/// it, so the UI's job is to make an invalid split unreachable in the first
/// place. That is what `adjusting(_:to:)` is for: the operator edits one
/// driver's share and the others absorb the difference, so the sum invariant
/// holds by construction at every intermediate step. There is no "apply"
/// button, no rejected intermediate, and every valid state — including any
/// up to five shares at zero — is reachable by repeated single-share
/// edits.
struct DriverTrafficSplit: Equatable, Sendable {
    var grok: Int
    var claude: Int
    var codex: Int
    var agy: Int
    var agy3p: Int = 0
    var kiro: Int = 0

    /// The engine's default and the behaviour-preserving state: everything on
    /// `claude` (the engine's default driver), nothing on the other drivers.
    /// A share of 0 is off for allocated work.
    static let engineDefault = DriverTrafficSplit(grok: 0, claude: 100, codex: 0, agy: 0)

    var total: Int { grok + claude + codex + agy + agy3p + kiro }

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
        }
        return next
    }

    /// Which drivers give way when `driver`'s share moves, in priority order.
    ///
    /// `claude` is first for the other five because it is the engine's default
    /// driver — the safest place for traffic nobody has deliberately claimed,
    /// and therefore both the natural donor when a share is raised and the
    /// natural recipient when one is lowered. Lowering `claude` itself has to
    /// go somewhere, and it goes to `codex` before `grok`, `agy`, or `agy-3p`:
    /// Grok, both Antigravity shares, and Kiro receive traffic only when explicitly increased.
    private static func donors(for driver: DriverSlug) -> [DriverSlug] {
        [.claude, .codex, .grok, .agy, .agy3p, .kiro].filter { $0 != driver }
    }

    /// This split with `driver` set to `value`, the difference taken from (or
    /// given back to) the other five in `donors(for:)` order. The result always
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

    /// Decode the nested six-share object. Missing `agy-3p` and `kiro` shares
    /// default to 0 so stored four- and five-share payloads still decode. Missing or invalid original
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
        let decoded = DriverTrafficSplit(grok: grok, claude: claude, codex: codex, agy: agy, agy3p: agy3p, kiro: kiro)
        return decoded.isValid ? decoded : nil
    }
}

/// Additive routing snapshot on `driver_traffic_split_result`. Older
/// payloads omit these fields; `empty` is that decode.
struct DriverEffectiveRouting: Equatable, Sendable {
    var effective: DriverTrafficSplit?
    var exclusions: [String]
    var allUnavailable: Bool
    var designInvestigationDrivers: [String]? = nil
    var investigationReasoningDrivers: [String]? = nil

    static let empty = DriverEffectiveRouting(effective: nil, exclusions: [], allUnavailable: false)

    var capabilityHelp: String {
        // `designInvestigationDrivers` is design and investigation *kinds*.
        // `investigationReasoningDrivers` is ordinary (non-design,
        // non-investigation) rows with Investigation reasoning. Design
        // postmortems stay on the ordinary split even with that reasoning.
        let otherInvestigation =
            "other kinds of work with Investigation reasoning (except design postmortems)"
        guard let designDrivers = designInvestigationDrivers else {
            return "Design and investigation rows, and \(otherInvestigation), require a driver with a design/investigation model."
        }
        let investigationDrivers = investigationReasoningDrivers ?? designDrivers
        let displayName: (String) -> String = { DriverSlug(rawValue: $0)?.displayName ?? $0 }
        let designNames = designDrivers.map(displayName)
        if designDrivers == investigationDrivers {
            let excluded = DriverSlug.allCases
                .filter { !designDrivers.contains($0.rawValue) }
                .map(\.displayName)
            let eligible = designNames.isEmpty
                ? "No registered driver currently supports design and investigation rows or \(otherInvestigation)."
                : "Design and investigation rows, and \(otherInvestigation), can only go to \(designNames.formatted(.list(type: .and)))."
            return eligible + (excluded.isEmpty ? "" : " \(excluded.formatted(.list(type: .and))) cannot receive them through this split.")
        }
        let eligible: String
        if !designDrivers.isEmpty && designDrivers.allSatisfy(investigationDrivers.contains) {
            let extraNames = investigationDrivers
                .filter { !designDrivers.contains($0) }
                .map(displayName)
            eligible = "Design and investigation rows can only go to \(designNames.formatted(.list(type: .and))); \(otherInvestigation) can also go to \(extraNames.formatted(.list(type: .and)))."
        } else {
            let invNames = investigationDrivers.map(displayName)
            let designPart = designNames.isEmpty
                ? "No registered driver currently supports design and investigation rows"
                : "Design and investigation rows can only go to \(designNames.formatted(.list(type: .and)))"
            let invPart = invNames.isEmpty
                ? "no registered driver currently supports \(otherInvestigation)"
                : "\(otherInvestigation) can only go to \(invNames.formatted(.list(type: .and)))"
            eligible = "\(designPart); \(invPart)."
        }
        let excluded = DriverSlug.allCases
            .filter { !designDrivers.contains($0.rawValue) && !investigationDrivers.contains($0.rawValue) }
            .map(\.displayName)
        return eligible + (excluded.isEmpty ? "" : " \(excluded.formatted(.list(type: .and))) cannot receive either through this split.")
    }

    static func decode(from payload: [String: Any]) -> DriverEffectiveRouting {
        let effective = (payload["effective"] as? [String: Any]).flatMap(DriverTrafficSplit.decode)
        let exclusions = payload["exclusions"] as? [String] ?? []
        let allUnavailable = (payload["all_unavailable"] as? NSNumber)?.boolValue ?? false
        return DriverEffectiveRouting(
            effective: effective,
            exclusions: exclusions,
            allUnavailable: allUnavailable,
            designInvestigationDrivers: payload["design_investigation_drivers"] as? [String],
            investigationReasoningDrivers: payload["investigation_reasoning_drivers"] as? [String]
        )
    }
}
