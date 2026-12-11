import AppKit
import SwiftUI

/// Closing the main Boss window is equivalent to quitting the app; auxiliary
/// windows (settings, review guide, viewers, ...) close without quitting.
enum MainWindowQuit {
    static let mainWindowIdentifier = NSUserInterfaceItemIdentifier("boss.main-window")

    /// Whether a closing window should drive `NSApp.terminate`. Pure so the
    /// main-vs-auxiliary decision is testable without constructing windows.
    static func shouldQuit(
        closingWindowIdentifier: NSUserInterfaceItemIdentifier?,
        isTerminating: Bool
    ) -> Bool {
        !isTerminating && closingWindowIdentifier == mainWindowIdentifier
    }

    /// The main window, if it still exists among `windows`.
    static func mainWindow(in windows: [NSWindow]) -> NSWindow? {
        windows.first { $0.identifier == mainWindowIdentifier }
    }

    /// Dock-click decision. Returns true when AppKit/SwiftUI should create a
    /// fresh main window; otherwise surfaces the existing one and returns false.
    @MainActor
    static func handleReopen(windows: [NSWindow]) -> Bool {
        guard let main = mainWindow(in: windows) else { return true }
        if main.isMiniaturized { main.deminiaturize(nil) }
        main.makeKeyAndOrderFront(nil)
        return false
    }
}

/// Tags the hosting window as the main window so close/reopen handling can
/// tell it apart from auxiliary windows.
struct MainWindowTagger: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView { TaggerView() }
    func updateNSView(_ nsView: NSView, context: Context) {}

    private final class TaggerView: NSView {
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            window?.identifier = MainWindowQuit.mainWindowIdentifier
        }
    }
}
