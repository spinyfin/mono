import AppKit

/// Applies capture settings to real windows, including fixture paths that do
/// not use the app's primary window. Defaults belong to each window, not to
/// whichever plan entry happened to run previously.
@MainActor
enum BossCaptureWindowConfiguration {
    /// The main `WindowGroup`'s documented default content size. Capture must
    /// not inherit AppKit's restored frame: an isolated capture process shares
    /// the production bundle id, and a restored full-screen/portrait frame can
    /// be larger than the display, unstable under `cacheDisplay`, or both.
    static let primaryContentSize = CGSize(width: 1060, height: 680)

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

    /// Pin the primary window's default content size to `primaryContentSize` so
    /// `prepare(..., ephemeral: false)` never caches or restores an AppKit-saved
    /// production frame.
    static func registerPrimaryWindowDefaultSize(_ window: NSWindow) {
        originalSizes.setObject(NSValue(size: primaryContentSize), forKey: window)
    }

    /// Run before dispatch so a reused main window cannot carry appearance or
    /// size from an earlier entry into the next entry's initial layout.
    static func resetPrimaryWindow() {
        guard let window = BossWindowCapture.pickWindow(from: NSApp.windows) else { return }
        resetPrimaryWindow(window)
    }

    /// Reset the primary capture window to the requested size, or to the
    /// app's canonical default when this entry has no `--capture-size`.
    /// `prepare` still handles appearance; pinning `originalSizes` prevents a
    /// subsequent `prepare(..., ephemeral: false)` from reverting to AppKit's
    /// restored frame.
    static func resetPrimaryWindow(_ window: NSWindow, args: BossCaptureArgs = .shared) {
        registerPrimaryWindowDefaultSize(window)
        prepare(window, args: args, ephemeral: false)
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
