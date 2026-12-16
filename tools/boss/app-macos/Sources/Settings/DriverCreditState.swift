import Foundation
import CoreFoundation

struct DriverCreditState: Equatable, Sendable {
    var enabled: Bool?
    var balance: UInt64?

    var available: Bool { enabled == true && (balance ?? 0) > 0 }

    var summary: String {
        let preference = enabled.map { $0 ? "Enabled" : "Disabled" } ?? "Unknown"
        let remaining = balance.map { $0.formatted() } ?? "Unknown"
        return "AI Credit Overages: \(preference) · Available AI Credits: \(remaining)"
    }

    static func decode(_ value: Any?) -> DriverCreditState? {
        guard let raw = value as? [String: Any] else { return nil }
        let enabled = (raw["enabled"] as? NSNumber).flatMap {
            CFGetTypeID($0) == CFBooleanGetTypeID() ? $0.boolValue : nil
        }
        let balance = (raw["remaining_credits"] as? NSNumber).flatMap { number -> UInt64? in
            guard CFGetTypeID(number) != CFBooleanGetTypeID() else { return nil }
            return UInt64(number.stringValue)
        }
        return DriverCreditState(enabled: enabled, balance: balance)
    }
}
