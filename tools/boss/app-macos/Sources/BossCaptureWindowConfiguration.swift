import AppKit

/// Applies capture settings to real windows, including fixture paths that do
/// not use the app's primary window. Defaults belong to each window, not to
/// whichever plan entry happened to run previously.
@MainActor
enum BossCaptureWindowConfiguration {
    private static let originalSizes = NSMapTable<NSWindow, NSValue>(
        keyOptions: .weakMemory, valueOptions: .strongMemory
    )

    @discardableResult
    static func prepare(
        _ window: NSWindow,
        args: BossCaptureArgs = .shared,
        ephemeral: Bool = true
    ) -> Bool {
        if ephemeral {
            window.identifier = BossWindowCapture.ephemeralWindowIdentifier
        }
        let appearance = args.nsAppearance
        let appearanceChanged = (!ephemeral || appearance != nil)
            && window.appearance?.name != appearance?.name
        if !ephemeral || appearance != nil {
            window.appearance = appearance
        }
        let current = window.contentRect(forFrameRect: window.frame).size
        if originalSizes.object(forKey: window) == nil {
            originalSizes.setObject(NSValue(size: current), forKey: window)
        }
        let defaultSize = ephemeral ? current : originalSizes.object(forKey: window)!.sizeValue
        let size = args.captureSize ?? defaultSize
        guard current != size else { return appearanceChanged }
        window.setContentSize(size)
        window.contentView?.layoutSubtreeIfNeeded()
        window.contentView?.superview?.layoutSubtreeIfNeeded()
        return true
    }

    /// Run before dispatch so a reused main window cannot carry appearance or
    /// size from an earlier entry into the next entry's initial layout.
    static func resetPrimaryWindow() {
        guard let window = BossWindowCapture.pickWindow(from: NSApp.windows) else { return }
        prepare(window, ephemeral: false)
    }

    /// Most fixtures have already waited before reaching the shared capture
    /// path. After a size or appearance change, give SwiftUI and WebKit the
    /// requested settling interval again. Pump the run
    /// loop so asynchronous layout can complete without ordering the window.
    static func prepareAndSettle(_ window: NSWindow, ephemeral: Bool = true) {
        let args = BossCaptureArgs.shared
        if prepare(window, args: args, ephemeral: ephemeral) {
            RunLoop.current.run(until: Date(timeIntervalSinceNow: args.captureAfter))
        }
        if let size = args.captureSize,
           window.contentRect(forFrameRect: window.frame).size != size {
            BossWindowCapture.failWithInvalidArguments([
                "fixture window cannot honour --capture-size=\(size.width)x\(size.height)"
            ])
        }
    }
}
