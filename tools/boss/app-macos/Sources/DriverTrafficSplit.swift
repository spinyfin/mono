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

/// Additive routing snapshot on `driver_traffic_split_result`. Older
/// payloads omit these fields; `empty` is that decode.
struct DriverEffectiveRouting: Equatable, Sendable {
    var effective: DriverTrafficSplit?
    var exclusions: [String]
    var allUnavailable: Bool

    static let empty = DriverEffectiveRouting(effective: nil, exclusions: [], allUnavailable: false)

    static func decode(from payload: [String: Any]) -> DriverEffectiveRouting {
        let effective = (payload["effective"] as? [String: Any]).flatMap(DriverTrafficSplit.decode)
        let exclusions = payload["exclusions"] as? [String] ?? []
        let allUnavailable = (payload["all_unavailable"] as? NSNumber)?.boolValue ?? false
        return DriverEffectiveRouting(
            effective: effective,
            exclusions: exclusions,
            allUnavailable: allUnavailable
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
