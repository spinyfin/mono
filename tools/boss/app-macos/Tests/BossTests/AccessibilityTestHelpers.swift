import AppKit

/// Shared AppKit/SwiftUI accessibility-tree helpers for hosted-view tests.
///
/// SwiftUI builds its virtual accessibility tree only while an AX client is
/// active, and its virtual nodes implement accessibility selectors without
/// declaring conformance to the full `NSAccessibilityProtocol`. Keeping the
/// private-selector accessors in one file avoids duplicating them across test
/// suites.
@MainActor
enum AccessibilityTestHelpers {
    static func withAccessibilityTree<T>(_ body: () throws -> T) rethrows -> T {
        _ = NSApplication.shared.perform(
            NSSelectorFromString("accessibilitySetValue:forAttribute:"),
            with: NSNumber(value: true),
            with: "AXEnhancedUserInterface"
        )
        defer {
            _ = NSApplication.shared.perform(
                NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                with: NSNumber(value: false),
                with: "AXEnhancedUserInterface"
            )
        }
        return try body()
    }

    // SwiftUI virtual nodes implement accessibility selectors without declaring
    // conformance to the complete AppKit protocol.
    static func property(_ name: String, of node: NSObject) -> Any? {
        let selector = NSSelectorFromString(name)
        guard node.responds(to: selector) else { return nil }
        return node.perform(selector)?.takeUnretainedValue()
    }

    static func children(of node: NSObject) -> [Any] {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityChildren() ?? []
        }
        return property("accessibilityChildren", of: node) as? [Any] ?? []
    }

    static func identifier(of node: NSObject) -> String? {
        if let accessible = node as? any NSAccessibilityProtocol,
           let value = accessible.accessibilityIdentifier(), !value.isEmpty {
            return value
        }
        if let value = property("accessibilityIdentifier", of: node) as? String, !value.isEmpty {
            return value
        }
        return nil
    }

    static func role(of node: NSObject) -> String? {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityRole()?.rawValue
        }
        return property("accessibilityRole", of: node) as? String
    }

    static func label(of node: NSObject) -> String? {
        if let button = node as? NSButton, let value = button.accessibilityLabel(), !value.isEmpty {
            return value
        }
        if let accessible = node as? any NSAccessibilityProtocol,
           let value = accessible.accessibilityLabel(), !value.isEmpty {
            return value
        }
        return property("accessibilityLabel", of: node) as? String
            ?? property("accessibilityTitle", of: node) as? String
    }

    static func value(of node: NSObject) -> Any? {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityValue()
        }
        return property("accessibilityValue", of: node)
    }

    static func isHeading(_ node: NSObject) -> Bool {
        role(of: node) == "AXHeading"
    }

    static func isSelected(_ node: NSObject) -> Bool {
        if let accessible = node as? any NSAccessibilityProtocol, accessible.isAccessibilitySelected() {
            return true
        }
        let selector = NSSelectorFromString("isAccessibilitySelected")
        guard node.responds(to: selector) else { return false }
        typealias Getter = @convention(c) (AnyObject, Selector) -> Bool
        let getter = unsafeBitCast(node.method(for: selector), to: Getter.self)
        return getter(node, selector)
    }

    static func isEnabled(_ node: NSObject) -> Bool {
        if let accessible = node as? any NSAccessibilityProtocol { return accessible.isAccessibilityEnabled() }
        let selector = NSSelectorFromString("isAccessibilityEnabled")
        guard node.responds(to: selector) else { return false }
        typealias Getter = @convention(c) (AnyObject, Selector) -> Bool
        let getter = unsafeBitCast(node.method(for: selector), to: Getter.self)
        return getter(node, selector)
    }

    @discardableResult
    static func performPress(_ node: NSObject) -> Bool {
        if let button = node as? NSButton {
            button.performClick(nil)
            return true
        }
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityPerformPress()
        }
        let selector = NSSelectorFromString("accessibilityPerformPress")
        guard node.responds(to: selector) else { return false }
        typealias Press = @convention(c) (AnyObject, Selector) -> Bool
        let press = unsafeBitCast(node.method(for: selector), to: Press.self)
        return press(node, selector)
    }

    static func findFirst(in element: Any, matching predicate: (NSObject) -> Bool) -> NSObject? {
        guard let node = element as? NSObject else { return nil }
        if predicate(node) { return node }
        for child in children(of: node) {
            if let match = findFirst(in: child, matching: predicate) {
                return match
            }
        }
        return nil
    }

    static func findIdentifier(_ target: String, in element: Any) -> NSObject? {
        findFirst(in: element) { identifier(of: $0) == target }
    }

    static func findButton(labeled targetLabel: String, in element: Any) -> NSObject? {
        findFirst(in: element) {
            role(of: $0) == NSAccessibility.Role.button.rawValue && label(of: $0) == targetLabel
        }
    }

    static func walk(_ element: Any, visit: (NSObject) -> Void) {
        guard let node = element as? NSObject else { return }
        visit(node)
        for child in children(of: node) {
            walk(child, visit: visit)
        }
    }
}
