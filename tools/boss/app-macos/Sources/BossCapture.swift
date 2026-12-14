import AppKit
import Foundation
import os.log

private let captureLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "capture")

/// CLI flags for the agent-capture path.
///
/// ```
/// BOSS_SOCKET_PATH=/tmp/boss-shot-$ID.sock BOSS_ENGINE_AUTOSTART=0 \
///   bazel run //tools/boss/app-macos:Boss -- --capture-to /tmp/shot.png
/// ```
///
/// Optional `--capture-after <seconds>` delays the bitmap grab so SwiftUI
/// can finish its first layout pass (measured: captures are byte-identical
/// from 0.05s onward; the default is a safety margin, not a necessity).
struct BossCaptureArgs: Equatable, Sendable {
    /// Destination PNG path. `nil` means normal interactive launch.
    var captureTo: String?
    /// Delay before capture, in seconds.
    var captureAfter: TimeInterval
    /// Markdown file for `--capture-reveal-state=revision-brief`. Quiet
    /// capture reads this path instead of compiling a sample into the app.
    var captureBriefMarkdown: String?
    /// `light` or `dark`. Applied to `NSApp` and the captured window so
    /// chrome screenshots can pin appearance independently of the host.
    var captureAppearance: String?
    /// Optional `widthxheight` content size applied before the grab so
    /// trailing toolbar items stay out of the overflow chevron.
    var captureSize: CGSize?
    /// JSON file containing a `BossCapturePlan`. When set, the app performs
    /// every entry sequentially in one launch instead of one `--capture-to`
    /// launch per image.
    var capturePlan: String?
    /// Overall capture watchdog in seconds. `nil` uses
    /// `BossCapturePlan.defaultTimeout`.
    var captureTimeout: TimeInterval?
    /// Validation errors for present-but-invalid capture flags (e.g. a typo in
    /// `--capture-appearance` or malformed `--capture-size`). Checked at
    /// capture startup so invalid flags fail loudly instead of silently
    /// falling back to the host appearance or default window size.
    var parseErrors: [String] = []

    static let defaultCaptureAfter: TimeInterval = 0.6

    /// Parsed from the arguments of the capture currently running. A plan
    /// swaps `CaptureInvocation.arguments` between entries, so per-entry
    /// appearance, size, brief, and output all resolve through this value.
    static var shared: BossCaptureArgs { parse(CaptureInvocation.arguments) }

    static func parse(_ arguments: [String]) -> BossCaptureArgs {
        var captureTo: String?
        var captureAfter = defaultCaptureAfter
        var captureBriefMarkdown: String?
        var captureAppearance: String?
        var captureSize: CGSize?
        var capturePlan: String?
        var captureTimeout: TimeInterval?
        var parseErrors: [String] = []
        var i = 1 // skip argv[0]
        while i < arguments.count {
            let arg = arguments[i]
            if arg == "--capture-to", i + 1 < arguments.count {
                captureTo = arguments[i + 1]
                i += 2
                continue
            }
            if arg.hasPrefix("--capture-to=") {
                captureTo = String(arg.dropFirst("--capture-to=".count))
                i += 1
                continue
            }
            if arg == "--capture-after", i + 1 < arguments.count {
                if let value = TimeInterval(arguments[i + 1]) {
                    captureAfter = max(0, value)
                }
                i += 2
                continue
            }
            if arg.hasPrefix("--capture-after=") {
                if let value = TimeInterval(String(arg.dropFirst("--capture-after=".count))) {
                    captureAfter = max(0, value)
                }
                i += 1
                continue
            }
            if arg == "--capture-brief-markdown", i + 1 < arguments.count {
                captureBriefMarkdown = arguments[i + 1]
                i += 2
                continue
            }
            if arg.hasPrefix("--capture-brief-markdown=") {
                captureBriefMarkdown = String(arg.dropFirst("--capture-brief-markdown=".count))
                i += 1
                continue
            }
            if arg == "--capture-appearance" {
                if i + 1 < arguments.count {
                    let raw = arguments[i + 1]
                    if let normalized = normalizedAppearance(raw) {
                        captureAppearance = normalized
                    } else {
                        parseErrors.append("invalid --capture-appearance '\(raw)': expected 'light' or 'dark'")
                    }
                    i += 2
                } else {
                    parseErrors.append("missing value for --capture-appearance: expected 'light' or 'dark'")
                    i += 1
                }
                continue
            }
            if arg.hasPrefix("--capture-appearance=") {
                let raw = String(arg.dropFirst("--capture-appearance=".count))
                if let normalized = normalizedAppearance(raw) {
                    captureAppearance = normalized
                } else {
                    parseErrors.append("invalid --capture-appearance '\(raw)': expected 'light' or 'dark'")
                }
                i += 1
                continue
            }
            if arg == "--capture-size" {
                if i + 1 < arguments.count {
                    let raw = arguments[i + 1]
                    if let parsed = parseSize(raw) {
                        captureSize = parsed
                    } else {
                        parseErrors.append(
                            "invalid --capture-size '\(raw)': expected WxH with finite width and height > 1 (e.g. 1600x720)"
                        )
                    }
                    i += 2
                } else {
                    parseErrors.append("missing value for --capture-size: expected WxH (e.g. 1600x720)")
                    i += 1
                }
                continue
            }
            if arg.hasPrefix("--capture-size=") {
                let raw = String(arg.dropFirst("--capture-size=".count))
                if let parsed = parseSize(raw) {
                    captureSize = parsed
                } else {
                    parseErrors.append(
                        "invalid --capture-size '\(raw)': expected WxH with finite width and height > 1 (e.g. 1600x720)"
                    )
                }
                i += 1
                continue
            }
            if arg == "--capture-plan" {
                if i + 1 < arguments.count {
                    capturePlan = arguments[i + 1]
                    i += 2
                } else {
                    parseErrors.append("missing value for --capture-plan: expected a JSON plan file path")
                    i += 1
                }
                continue
            }
            if arg.hasPrefix("--capture-plan=") {
                capturePlan = String(arg.dropFirst("--capture-plan=".count))
                i += 1
                continue
            }
            if arg == "--capture-timeout" {
                if i + 1 < arguments.count {
                    if let parsed = parseTimeout(arguments[i + 1]) {
                        captureTimeout = parsed
                    } else {
                        parseErrors.append(
                            "invalid --capture-timeout '\(arguments[i + 1])': expected finite seconds > 0"
                        )
                    }
                    i += 2
                } else {
                    parseErrors.append("missing value for --capture-timeout: expected finite seconds > 0")
                    i += 1
                }
                continue
            }
            if arg.hasPrefix("--capture-timeout=") {
                let raw = String(arg.dropFirst("--capture-timeout=".count))
                if let parsed = parseTimeout(raw) {
                    captureTimeout = parsed
                } else {
                    parseErrors.append(
                        "invalid --capture-timeout '\(raw)': expected finite seconds > 0"
                    )
                }
                i += 1
                continue
            }
            i += 1
        }
        if capturePlan != nil, captureTo != nil {
            parseErrors.append("use only one of --capture-plan or --capture-to")
        }
        return BossCaptureArgs(
            captureTo: captureTo,
            captureAfter: captureAfter,
            captureBriefMarkdown: captureBriefMarkdown,
            captureAppearance: captureAppearance,
            captureSize: captureSize,
            capturePlan: capturePlan,
            captureTimeout: captureTimeout,
            parseErrors: parseErrors
        )
    }

    var isCaptureMode: Bool { captureTo != nil || capturePlan != nil }

    var nsAppearance: NSAppearance? {
        switch captureAppearance {
        case "dark": return NSAppearance(named: .darkAqua)
        case "light": return NSAppearance(named: .aqua)
        default: return nil
        }
    }

    /// Pin `NSApp` appearance before SwiftUI's first layout when a capture
    /// requests light or dark explicitly.
    @MainActor
    func applyAppearanceIfRequested() {
        guard let nsAppearance else { return }
        NSApp.appearance = nsAppearance
    }

    static func normalizedAppearance(_ raw: String) -> String? {
        switch raw.lowercased() {
        case "dark": return "dark"
        case "light": return "light"
        default: return nil
        }
    }

    static func parseSize(_ raw: String) -> CGSize? {
        let parts = raw.lowercased().split(separator: "x", omittingEmptySubsequences: false)
        guard parts.count == 2,
              let width = Double(parts[0]),
              let height = Double(parts[1]),
              width.isFinite,
              height.isFinite,
              width > 1,
              height > 1
        else { return nil }
        return CGSize(width: width, height: height)
    }

    private static func parseTimeout(_ raw: String) -> TimeInterval? {
        guard let value = TimeInterval(raw), value.isFinite, value > 0 else { return nil }
        return value
    }
}

/// In-process window capture via `cacheDisplay` — no ScreenCaptureKit,
/// no `screencapture`, no `CGWindowListCreateImage`, no TCC grant.
///
/// Captures `contentView.superview` (not `contentView`) so the unified
/// titlebar / toolbar are included. Under SwiftUI `WindowGroup` the two
/// views share identical bounds, so size cannot distinguish them.
enum BossWindowCapture {
    /// Identifier stamped on windows created by a capture entry, so a plan can
    /// close them between entries without touching the app's own WindowGroup
    /// window (which default `--capture-to` captures reuse).
    static let ephemeralWindowIdentifier = NSUserInterfaceItemIdentifier(
        "dev.spinyfin.bossmacapp.agent-capture.ephemeral"
    )

    enum CaptureError: Error, CustomStringConvertible {
        case noWindow
        case noFrameView
        case emptyBounds
        case bitmapFailed
        case blankImage(width: Int, height: Int, nonBlankFraction: Double)
        case writeFailed(path: String, underlying: String)
        case notIsolated
        case invalidArguments([String])

        var description: String {
            switch self {
            case .noWindow:
                return "capture failed: NSApp.windows is empty (no WindowGroup window created)"
            case .noFrameView:
                return "capture failed: window.contentView?.superview is nil"
            case .emptyBounds:
                return "capture failed: frame view bounds are empty"
            case .bitmapFailed:
                return "capture failed: bitmapImageRepForCachingDisplay returned nil"
            case .blankImage(let w, let h, let frac):
                return "capture failed: image \(w)x\(h) is effectively blank (non-blank fraction \(String(format: "%.4f", frac))) — a green empty shot is worse than no shot"
            case .writeFailed(let path, let underlying):
                return "capture failed: could not write PNG to \(path): \(underlying)"
            case .notIsolated:
                return "capture failed: --capture-to requires BOSS_SOCKET_PATH set to a non-production socket (not \(BossEnginePaths.defaultProductionSocket))"
            case .invalidArguments(let errors):
                return "capture failed: \(errors.joined(separator: "; "))"
            }
        }
    }

    /// With `--capture-dump-scroll`, print every NSScrollView's visible rect
    /// and document size before the grab so a capture can be compared
    /// numerically, not just by eye.
    @MainActor
    static func dumpScrollOffsets(in view: NSView?, label: String) {
        guard CaptureInvocation.arguments.contains("--capture-dump-scroll"), let view else { return }
        func walk(_ view: NSView) {
            if let scroll = view as? NSScrollView {
                let r = scroll.documentVisibleRect
                let d = scroll.documentView?.frame.size ?? .zero
                print("\(label) scrollview visible=\(Int(r.origin.x)),\(Int(r.origin.y)) size=\(Int(r.width))x\(Int(r.height)) doc=\(Int(d.width))x\(Int(d.height))")
            }
            for sub in view.subviews { walk(sub) }
        }
        walk(view)
        fflush(stdout)
    }

    /// Capture the primary window's chrome + content to `path` as PNG.
    ///
    /// The window need not be ordered front or key — measured: a never-ordered
    /// window (`isVisible == false`) captures correctly and byte-identically
    /// to an on-screen one. Do **not** call `NSApp.activate` or
    /// `makeKeyAndOrderFront` from the capture path.
    @MainActor
    static func capturePrimaryWindow(to path: String) throws {
        guard BossEnginePaths.isIsolatedInstance else {
            throw CaptureError.notIsolated
        }
        let args = BossCaptureArgs.shared
        if !args.parseErrors.isEmpty {
            throw CaptureError.invalidArguments(args.parseErrors)
        }
        guard let window = pickWindow() else {
            throw CaptureError.noWindow
        }
        args.applyAppearanceIfRequested()
        if let appearance = args.nsAppearance {
            window.appearance = appearance
        }
        if let size = args.captureSize {
            window.setContentSize(size)
        }
        window.contentView?.layoutSubtreeIfNeeded()
        window.contentView?.superview?.layoutSubtreeIfNeeded()
        // This is the app's own WindowGroup window, not a fixture window.
        // A plan reuses it across entries, so it must not be tagged ephemeral.
        try captureWindow(window, to: path, ephemeral: false)
    }

    /// Fixture captures must use their own window rather than a startup WindowGroup.
    ///
    /// `ephemeral` marks windows created for a single capture entry so the
    /// plan runner can close them before the next entry; the app's own window
    /// is preserved for default `--capture-to` reuse.
    @MainActor
    static func captureWindow(_ window: NSWindow, to path: String, ephemeral: Bool = true) throws {
        guard BossEnginePaths.isIsolatedInstance else {
            throw CaptureError.notIsolated
        }
        if ephemeral {
            window.identifier = ephemeralWindowIdentifier
        }
        let (_, rep) = try windowBitmap(window)
        try writeCapture(rep, window: window, to: path)
    }

    @MainActor
    static func windowBitmap(_ window: NSWindow) throws -> (NSView, NSBitmapImageRep) {
        guard BossEnginePaths.isIsolatedInstance else {
            throw CaptureError.notIsolated
        }
        // contentView.superview includes the titlebar / unified toolbar.
        // Capturing contentView alone leaves a black band where chrome should be.
        guard let frameView = window.contentView?.superview else {
            throw CaptureError.noFrameView
        }
        frameView.layoutSubtreeIfNeeded()
        dumpScrollOffsets(in: frameView, label: "capture")
        let bounds = frameView.bounds
        guard bounds.width > 1, bounds.height > 1 else {
            throw CaptureError.emptyBounds
        }
        guard let rep = frameView.bitmapImageRepForCachingDisplay(in: bounds) else {
            throw CaptureError.bitmapFailed
        }
        frameView.cacheDisplay(in: bounds, to: rep)
        return (frameView, rep)
    }

    @MainActor
    static func writeCapture(_ rep: NSBitmapImageRep, window: NSWindow, to path: String) throws {
        let (nonBlank, total) = sampleNonBlankPixels(rep)
        let fraction = total == 0 ? 0.0 : Double(nonBlank) / Double(total)
        // A real Boss chrome+detail render has substantial non-blank content
        // even with a flat white sidebar (NavigationSplitView + .listStyle(.sidebar)
        // loses row *text* under cacheDisplay, but the detail pane and toolbar
        // still paint). Below ~1% is "all one colour" territory.
        if fraction < 0.01 {
            throw CaptureError.blankImage(
                width: rep.pixelsWide,
                height: rep.pixelsHigh,
                nonBlankFraction: fraction
            )
        }

        guard let data = rep.representation(using: .png, properties: [:]) else {
            throw CaptureError.bitmapFailed
        }
        do {
            try data.write(to: URL(fileURLWithPath: path), options: .atomic)
        } catch {
            throw CaptureError.writeFailed(path: path, underlying: error.localizedDescription)
        }
        captureLog.notice(
            "wrote capture \(path, privacy: .public) \(rep.pixelsWide)x\(rep.pixelsHigh) nonBlank=\(fraction, format: .fixed(precision: 3)) windowVisible=\(window.isVisible)"
        )
    }

    /// Close fixture windows created by the previous plan entry. The app's
    /// own WindowGroup window is never tagged ephemeral, so default
    /// `--capture-to` entries keep reusing it.
    @MainActor
    static func closeEphemeralCaptureWindows() {
        for window in NSApp.windows where window.identifier == ephemeralWindowIdentifier {
            window.isReleasedWhenClosed = false
            window.close()
        }
    }

    /// Prefer a titled content window; fall back to any window with a contentView.
    @MainActor
    private static func pickWindow() -> NSWindow? {
        pickWindow(from: NSApp.windows)
    }

    /// Ranking inputs for `pickWindowIndex`. Extracted so tests can pin the
    /// preference order without constructing `NSWindow` (the XCTest host
    /// segfaults on window + `cacheDisplay`).
    struct WindowCandidate: Equatable, Sendable {
        var title: String
        var area: CGFloat
        var isTitled: Bool
        var hasContentView: Bool
    }

    /// Prefer the agent-capture main window, then the largest titled window.
    /// Auxiliary `Window` scenes (UI Stalls, Metrics, …) can appear first in
    /// `NSApp.windows` on macOS 26 even when they are not the `WindowGroup`
    /// content, which made `--capture-to` grab the wrong chrome.
    static func pickWindowIndex(from windows: [WindowCandidate]) -> Int? {
        let titled = windows.enumerated().filter {
            $0.element.hasContentView && $0.element.isTitled
        }
        if let capture = titled.first(where: {
            $0.element.title.localizedCaseInsensitiveContains("agent capture")
        }) {
            return capture.offset
        }
        if let largest = titled.max(by: { $0.element.area < $1.element.area }) {
            return largest.offset
        }
        return windows.firstIndex(where: \.hasContentView)
    }

    @MainActor
    static func pickWindow(from windows: [NSWindow]) -> NSWindow? {
        let candidates = windows.map { window in
            WindowCandidate(
                title: window.title,
                area: window.frame.width * window.frame.height,
                isTitled: window.styleMask.contains(.titled),
                hasContentView: window.contentView != nil
            )
        }
        guard let index = pickWindowIndex(from: candidates) else { return nil }
        return windows[index]
    }

    /// Count non-near-white / non-near-black samples across a coarse grid.
    /// Near-uniform fills (solid white sidebar, solid black void) contribute
    /// little; real UI chrome and detail content contribute a lot.
    ///
    /// Reads raw sRGB bytes when available so colour-space conversion in
    /// `colorAt` cannot collapse a mid-tone fill to "near black".
    static func sampleNonBlankPixels(_ rep: NSBitmapImageRep) -> (nonBlank: Int, total: Int) {
        let w = rep.pixelsWide
        let h = rep.pixelsHigh
        guard w > 0, h > 0 else { return (0, 0) }
        let step = max(1, min(w, h) / 48)
        var nonBlank = 0
        var total = 0
        let spp = rep.samplesPerPixel
        let hasAlpha = rep.hasAlpha
        let bytes = rep.bitmapData
        let bpr = rep.bytesPerRow
        for y in stride(from: 0, to: h, by: step) {
            for x in stride(from: 0, to: w, by: step) {
                total += 1
                let r: CGFloat
                let g: CGFloat
                let b: CGFloat
                if let bytes, spp >= 3, bpr > 0 {
                    let offset = y * bpr + x * spp
                    r = CGFloat(bytes[offset]) / 255.0
                    g = CGFloat(bytes[offset + 1]) / 255.0
                    b = CGFloat(bytes[offset + 2]) / 255.0
                    _ = hasAlpha
                } else if let color = rep.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB) {
                    r = color.redComponent
                    g = color.greenComponent
                    b = color.blueComponent
                } else {
                    continue
                }
                // Not near-white AND not near-black → content.
                let nearWhite = r > 0.92 && g > 0.92 && b > 0.92
                let nearBlack = r < 0.08 && g < 0.08 && b < 0.08
                if !nearWhite && !nearBlack {
                    nonBlank += 1
                }
            }
        }
        return (nonBlank, total)
    }

    /// Schedule capture after `delay`, with a short retry loop for the
    /// macOS 26 command-line launch regression (FB21087054) where
    /// `NSApp.windows` can be empty intermittently.
    @MainActor
    static func scheduleCapture(to path: String, after delay: TimeInterval) {
        let run = {
            Task { @MainActor in
                await runCaptureWithRetry(to: path)
            }
        }
        if delay <= 0 {
            _ = run()
        } else {
            DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
                _ = run()
            }
        }
    }

    @MainActor
    private static func runCaptureWithRetry(to path: String) async {
        let maxAttempts = 8
        var lastError: Error = CaptureError.noWindow
        for attempt in 1...maxAttempts {
            if NSApp.windows.contains(where: { $0.contentView != nil }) {
                do {
                    try capturePrimaryWindow(to: path)
                    NSApp.terminate(nil)
                    return
                } catch let error as CaptureError {
                    lastError = error
                    // Only no-window is retry-worthy (FB21087054). Everything
                    // else fails loudly — a green blank shot is worse than no shot.
                    if case .noWindow = error {
                        // fall through to retry
                    } else {
                        failAndExit(error)
                    }
                } catch {
                    lastError = error
                }
            } else {
                lastError = CaptureError.noWindow
            }
            if attempt < maxAttempts {
                try? await Task.sleep(nanoseconds: 150_000_000)
            }
        }
        failAndExit(lastError)
    }

    static func failWithInvalidArguments(_ errors: [String]) -> Never {
        failAndExit(CaptureError.invalidArguments(errors))
    }

    private static func failAndExit(_ error: Error) -> Never {
        let message = "Boss capture: \(error)\n"
        fputs(message, stderr)
        captureLog.error("\(message, privacy: .public)")
        // Exit non-zero so a worker's shell sees the failure.
        exit(1)
    }
}
