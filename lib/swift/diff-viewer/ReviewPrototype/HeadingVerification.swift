import AppKit
import SwiftUI

@MainActor
enum HeadingVerification {
    static func run(samples: [ReviewSample]) async throws {
        _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                         with: NSNumber(value: true), with: "AXEnhancedUserInterface")
        defer {
            _ = NSApplication.shared.perform(NSSelectorFromString("accessibilitySetValue:forAttribute:"),
                                             with: NSNumber(value: false), with: "AXEnhancedUserInterface")
        }
        for design in ReviewDesign.allCases {
            let state = ReviewState(samples: samples)
            state.design = design
            let host = NSHostingView(rootView: ReviewScreen(state: state))
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1440, height: 1000),
                                  styleMask: [.titled], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            window.contentView = host
            defer { window.contentView = nil; window.close() }
            try await settle(host)
            guard let heading = find("passage-heading-0", in: host) else {
                throw PrototypeError("No accessible passage heading in \(design.id)")
            }
            let label = property("accessibilityLabel", of: heading) as? String ?? ""
            let help = property("accessibilityHelp", of: heading) as? String ?? ""
            guard label.contains(state.passage.title), help.contains("Opens this change") else {
                throw PrototypeError("Heading does not announce its title and action: \(label), \(help)")
            }
            try press(heading)
            try await settle(host)
            guard state.detailOpen, state.selected == 0, state.depth == .keyLines else {
                throw PrototypeError("Heading did not open the combined level in \(design.id)")
            }
            try press(heading)
            try await settle(host)
            guard state.detailOpen else { throw PrototypeError("Repeated heading activation closed \(design.id)") }
            guard let body = find("passage-body-0", in: host),
                  (property("accessibilityRole", of: body) as? String) != "AXButton" else {
                throw PrototypeError("Selectable prose became a passage action in \(design.id)")
            }
            print("PASS: \(design.id) heading exposes one accessible activation action, opens Key lines, remains open on repeat; body stays separate")
        }
    }

    // SwiftUI's virtual AX nodes expose selectors without adopting the full
    // AppKit protocol, as in the app's hosted-view interaction tests.
    private static func property(_ name: String, of node: NSObject) -> Any? {
        let selector = NSSelectorFromString(name)
        guard node.responds(to: selector) else { return nil }
        return node.perform(selector)?.takeUnretainedValue()
    }

    private static func find(_ identifier: String, in node: NSObject) -> NSObject? {
        if property("accessibilityIdentifier", of: node) as? String == identifier { return node }
        for child in property("accessibilityChildren", of: node) as? [NSObject] ?? [] {
            if let found = find(identifier, in: child) { return found }
        }
        return nil
    }

    private static func press(_ node: NSObject) throws {
        let selector = NSSelectorFromString("accessibilityPerformPress")
        guard node.responds(to: selector) else { throw PrototypeError("Heading has no activation action") }
        typealias Press = @convention(c) (AnyObject, Selector) -> Bool
        let action = unsafeBitCast(node.method(for: selector), to: Press.self)
        guard action(node, selector) else { throw PrototypeError("Heading activation failed") }
    }

    private static func settle(_ host: NSView) async throws {
        for _ in 0..<4 {
            try await Task.sleep(for: .milliseconds(80))
            host.layoutSubtreeIfNeeded()
        }
    }
}
