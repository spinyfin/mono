#if os(macOS)
import AppKit
import SwiftUI
import XCTest

/// Hosts a SwiftUI view in a real, never-presented `NSWindow` so layout,
/// scroll geometry, and text-selection hit testing match the app.
@MainActor
enum HostedMarkdownWindow {
    struct Document {
        let window: NSWindow
        let hosting: NSView
    }

    static func settle(_ hosting: NSView, iterations: Int = 12, interval: TimeInterval = 0.05) {
        for _ in 0..<iterations {
            hosting.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(interval))
        }
    }

    static func host<Content: View>(
        _ rootView: Content,
        width: CGFloat,
        height: CGFloat = 820,
        file: StaticString = #filePath,
        line: UInt = #line
    ) -> Document {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: width, height: height),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        let hosting = NSHostingView(rootView: rootView)
        hosting.frame = NSRect(x: 0, y: 0, width: width, height: height)
        window.contentView = hosting
        XCTAssertFalse(
            window.isVisible, "layout window must never be presented", file: file, line: line)
        settle(hosting)
        XCTAssertFalse(
            window.isVisible, "layout window must never be presented", file: file, line: line)
        return Document(window: window, hosting: hosting)
    }

    static func descendants<T>(of root: NSView, as type: T.Type) -> [T] {
        var found: [T] = []
        func walk(_ view: NSView) {
            if let match = view as? T {
                found.append(match)
            }
            view.subviews.forEach(walk)
        }
        walk(root)
        return found
    }
}
#endif
