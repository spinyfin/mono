import Foundation
import CoreFoundation

struct DriverCreditState: Equatable, Sendable {
    struct MonetaryHeadroom: Equatable, Sendable {
        var remainingUSDCents: UInt64?
        var payable: Bool?
    }

    var enabled: Bool?
    var balance: UInt64?
    var claude: MonetaryHeadroom?

    var available: Bool {
        guard enabled == true else { return false }
        if let claude { return claude.payable == true && (claude.remainingUSDCents ?? 0) > 0 }
        return (balance ?? 0) > 0
    }

    var summary: String {
        if let claude {
            let state = enabled.map { $0 ? "enabled" : "disabled" } ?? "unknown"
            let headroom = claude.remainingUSDCents.map {
                "\((Double($0) / 100).formatted(.currency(code: "USD"))) monthly headroom remaining"
            } ?? "remaining monthly headroom unknown"
            let status = claude.payable.map { $0 ? "" : " · unavailable or exhausted" } ?? " · availability unreadable"
            return "Usage credits \(state) · \(headroom)\(status)"
        }
        let preference = enabled.map { $0 ? "Enabled" : "Disabled" } ?? "Unknown"
        let remaining = balance.map { $0.formatted() } ?? "Unknown"
        return "AI Credit Overages: \(preference) · Available AI Credits: \(remaining)"
    }

    static func decode(_ value: Any?) -> DriverCreditState? {
        guard let raw = value as? [String: Any] else { return nil }
        let claude = (raw["claude"] as? [String: Any]).map {
            MonetaryHeadroom(remainingUSDCents: unsignedInteger($0["remaining_usd_cents"]),
                payable: boolean($0["payable"]))
        }
        return DriverCreditState(enabled: boolean(raw["enabled"]),
            balance: unsignedInteger(raw["remaining_credits"]), claude: claude)
    }

    private static func boolean(_ value: Any?) -> Bool? {
        (value as? NSNumber).flatMap { CFGetTypeID($0) == CFBooleanGetTypeID() ? $0.boolValue : nil }
    }

    private static func unsignedInteger(_ value: Any?) -> UInt64? {
        (value as? NSNumber).flatMap { number in
            guard CFGetTypeID(number) != CFBooleanGetTypeID() else { return nil }
            return UInt64(number.stringValue)
        }
    }
}
