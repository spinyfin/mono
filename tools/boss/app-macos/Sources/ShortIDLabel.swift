import Foundation

/// Identifiers are strings, never locale-formatted quantities. Returning a
/// String also keeps SwiftUI from applying localized integer interpolation.
enum ShortIDLabel {
    static func task(_ number: Int) -> String { label("T", number) }
    static func project(_ number: Int) -> String { label("P", number) }
    static func automation(_ number: Int) -> String { label("A", number) }
    static func revision(_ number: Int) -> String { label("R", number) }
    static func pullRequest(_ number: Int) -> String { label("#", number) }

    private static func label(_ prefix: String, _ number: Int) -> String {
        prefix + String(number)
    }
}
