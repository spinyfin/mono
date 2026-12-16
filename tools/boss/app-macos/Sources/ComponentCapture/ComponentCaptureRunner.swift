import AppKit
import Foundation
import SwiftUI
import os

/// Headless CLI entry point for `//tools/boss/app-macos:component_capture`.
///
/// Renders registered SwiftUI views in real, non-presented `NSWindow`s via
/// `cacheDisplay` — no `.app` bundle, no Gatekeeper verification, no engine
/// launch, and real `NSScrollView` layout geometry.
public enum BossComponentCaptureCLI {
    @MainActor
    public static func run() {
        let code = execute(arguments: Swift.CommandLine.arguments)
        exit(code)
    }

    @MainActor
    static func execute(arguments: [String]) -> Int32 {
        let command = ComponentCaptureCommand.parse(arguments)
        switch command {
        case .help:
            print(usageText)
            return 0
        case .list:
            print("Available component capture scenes:\n\(ComponentCaptureRegistry.listDescription())")
            return 0
        case .invalid(let errors):
            fputs("component_capture: \(errors.joined(separator: "; "))\n\n\(usageText)\n", stderr)
            return 2
        case .runPlan(let path, let timeoutOverride):
            do {
                var plan = try ComponentCapturePlan.load(path: path)
                if let timeoutOverride { plan.timeout = timeoutOverride }
                return runPlan(plan)
            } catch {
                fputs("component_capture: \(error)\n", stderr)
                return 1
            }
        case .runSingle(let entry, let timeoutOverride):
            let plan = ComponentCapturePlan(entries: [entry], timeout: timeoutOverride)
            return runPlan(plan)
        }
    }

    @MainActor
    private static func runPlan(_ plan: ComponentCapturePlan) -> Int32 {
        let suiteName = "dev.spinyfin.bossmacapp.component-capture.\(UUID().uuidString)"
        setenv("BOSS_COMPONENT_CAPTURE_DEFAULTS_SUITE", suiteName, 1)
        defer {
            UserDefaults.standard.removePersistentDomain(forName: suiteName)
        }

        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)

        let jobs = plan.jobs
        let timeout = plan.timeout ?? ComponentCapturePlan.defaultTimeout
        let watchdog = ComponentCaptureWatchdog(timeout: timeout, totalJobs: jobs.count)
        watchdog.start()
        defer { watchdog.cancel() }

        do {
            for (index, job) in jobs.enumerated() {
                watchdog.update(index: index, output: job.output)
                let result = try ComponentCaptureRenderer.render(job)
                let stateLabel = job.state ?? "default"
                print(
                    "captured \(job.component) (\(stateLabel), \(job.appearance.rawValue)) -> "
                        + "\(job.output) (\(result.pixelsWide)x\(result.pixelsHigh) px)"
                )
                fflush(stdout)
            }
            return 0
        } catch {
            fputs("component_capture: \(error)\n", stderr)
            return 1
        }
    }

    static let usageText = """
    Usage:
      bazel run //tools/boss/app-macos:component_capture -- --plan /tmp/capture-plan.json
      bazel run //tools/boss/app-macos:component_capture -- --component <name> [--state <state>] --output /tmp/shot.png [--appearance light|dark|both] [--size WxH]
      bazel run //tools/boss/app-macos:component_capture -- --list

    Options:
      --plan <file.json>        Batch JSON plan (default: renders light and dark for each entry)
      --component <name>        Single-component scene name (see --list)
      --state <name>            Scene state / fixture variant
      --output <path.png>       Destination PNG path (suffixed with -light/-dark when rendering both)
      --appearance <mode>       light, dark, or both (default: both)
      --size <WxH>              Override scene default content size
      --after <seconds>         Run-loop settle duration (default: \(ComponentCapturePlan.defaultSettleSeconds)s)
      --fixture <path>          Optional fixture file path passed to the scene
      --expand-disclosures      Expand collapsed disclosure controls before capturing
      --include-window-chrome   Capture window titlebar chrome along with content
      --timeout <seconds>       Overall watchdog timeout (default: \(Int(ComponentCapturePlan.defaultTimeout))s)
      --list                    List registered component scenes and their states
    """
}

struct ComponentCaptureResult: Equatable, Sendable {
    var output: String
    var pixelsWide: Int
    var pixelsHigh: Int
    var nonBlankFraction: Double
}

enum ComponentCaptureRenderError: Error, CustomStringConvertible {
    case unknownComponent(String, available: [String])
    case missingAppearance(String)
    case emptyBounds
    case bitmapFailed
    case blankImage(output: String, width: Int, height: Int, nonBlankFraction: Double)
    case writeFailed(path: String, underlying: String)

    var description: String {
        switch self {
        case .unknownComponent(let name, let available):
            return "unknown component '\(name)'; available scenes: \(available.joined(separator: ", "))"
        case .missingAppearance(let name):
            return "could not resolve NSAppearance '\(name)'"
        case .emptyBounds:
            return "rendered view bounds are empty"
        case .bitmapFailed:
            return "bitmapImageRepForCachingDisplay or PNG encoding failed"
        case .blankImage(let output, let w, let h, let fraction):
            return "captured image \(output) (\(w)x\(h)) is effectively blank "
                + "(non-blank fraction \(String(format: "%.4f", fraction)))"
        case .writeFailed(let path, let underlying):
            return "could not write PNG to \(path): \(underlying)"
        }
    }
}

/// Renders one `ComponentCaptureJob` into a real, never-presented `NSWindow`
/// so SwiftUI scroll views and semantic colors lay out identically to the app.
@MainActor
enum ComponentCaptureRenderer {
    static func render(_ job: ComponentCaptureJob) throws -> ComponentCaptureResult {
        guard let scene = ComponentCaptureRegistry.scene(named: job.component) else {
            throw ComponentCaptureRenderError.unknownComponent(
                job.component,
                available: ComponentCaptureRegistry.scenes.map(\.name)
            )
        }
        guard let nsAppearance = NSAppearance(named: job.appearance.nsAppearanceName) else {
            throw ComponentCaptureRenderError.missingAppearance(job.appearance.rawValue)
        }

        let size = job.size ?? scene.defaultSize
        let context = ComponentCaptureContext(
            state: job.state,
            fixtureFile: job.fixtureFile,
            arguments: job.arguments,
            size: size,
            appearance: job.appearance
        )

        NSApp.appearance = nsAppearance
        let contentView = try scene.makeView(context)
        let rootView = contentView
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
            .environment(\.colorScheme, job.appearance.colorScheme)

        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.title = "Boss Component Capture [\(job.component)]"
        window.appearance = nsAppearance
        window.backgroundColor = .windowBackgroundColor

        let hosting = NSHostingView(rootView: rootView)
        hosting.appearance = nsAppearance
        hosting.frame = NSRect(origin: .zero, size: size)
        window.contentView = hosting
        defer {
            window.contentView = nil
            window.close()
        }

        let targetView: NSView
        if job.includeWindowChrome, let frameView = window.contentView?.superview {
            targetView = frameView
        } else {
            targetView = hosting
        }

        settle(view: targetView, appearance: nsAppearance, duration: job.after)
        if job.expandDisclosures {
            BossDisclosureCapture.expandAllCollapsedDisclosures(in: window)
            settle(view: targetView, appearance: nsAppearance, duration: max(0.1, job.after))
        }

        let rep = try captureBitmap(of: targetView, appearance: nsAppearance)
        let (nonBackground, total) = sampleNonBackgroundPixels(rep)
        let fraction = total == 0 ? 0.0 : Double(nonBackground) / Double(total)
        // Sparse light-mode states (e.g. empty/single panels) paint mostly
        // background plus dark text. Compare against the corner background
        // colour rather than discarding near-black text pixels, rejecting
        // genuinely uniform/unpainted bitmaps.
        if fraction < 0.001 {
            throw ComponentCaptureRenderError.blankImage(
                output: job.output,
                width: rep.pixelsWide,
                height: rep.pixelsHigh,
                nonBlankFraction: fraction
            )
        }

        guard let pngData = rep.representation(using: .png, properties: [:]) else {
            throw ComponentCaptureRenderError.bitmapFailed
        }

        let outputURL = URL(fileURLWithPath: job.output)
        do {
            try FileManager.default.createDirectory(
                at: outputURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try pngData.write(to: outputURL, options: .atomic)
        } catch {
            throw ComponentCaptureRenderError.writeFailed(
                path: job.output,
                underlying: error.localizedDescription
            )
        }

        return ComponentCaptureResult(
            output: job.output,
            pixelsWide: rep.pixelsWide,
            pixelsHigh: rep.pixelsHigh,
            nonBlankFraction: fraction
        )
    }

    /// Pump the run loop in short ticks inside the requested drawing appearance
    /// so SwiftUI layout, scroll-view geometry, and async fixture callbacks
    /// settle without ever presenting the window on screen.
    private static func settle(view: NSView, appearance: NSAppearance, duration: TimeInterval) {
        let deadline = Date().addingTimeInterval(max(0.05, duration))
        let tick: TimeInterval = 0.03
        repeat {
            appearance.performAsCurrentDrawingAppearance {
                view.needsLayout = true
                view.layoutSubtreeIfNeeded()
            }
            RunLoop.current.run(until: Date().addingTimeInterval(tick))
        } while Date() < deadline
        appearance.performAsCurrentDrawingAppearance {
            view.layoutSubtreeIfNeeded()
        }
    }

    private static func captureBitmap(
        of view: NSView,
        appearance: NSAppearance
    ) throws -> NSBitmapImageRep {
        let bounds = view.bounds
        guard bounds.width > 1, bounds.height > 1 else {
            throw ComponentCaptureRenderError.emptyBounds
        }
        var captured: NSBitmapImageRep?
        appearance.performAsCurrentDrawingAppearance {
            view.layoutSubtreeIfNeeded()
            if let rep = view.bitmapImageRepForCachingDisplay(in: bounds) {
                view.cacheDisplay(in: bounds, to: rep)
                captured = rep
            }
        }
        guard let captured else {
            throw ComponentCaptureRenderError.bitmapFailed
        }
        return captured
    }

    /// Count sampled pixels that differ noticeably from the corner background
    /// pixel `(0, 0)`. Unlike near-white/near-black filtering, this counts dark
    /// text on a light background and light text on a dark background while
    /// still rejecting uniformly solid/blank captures.
    nonisolated static func sampleNonBackgroundPixels(
        _ rep: NSBitmapImageRep
    ) -> (nonBackground: Int, total: Int) {
        let w = rep.pixelsWide
        let h = rep.pixelsHigh
        guard w > 0, h > 0, let bytes = rep.bitmapData, rep.samplesPerPixel >= 3, rep.bytesPerRow > 0 else {
            return (0, 0)
        }
        let spp = rep.samplesPerPixel
        let bpr = rep.bytesPerRow
        let bgR = Int(bytes[0])
        let bgG = Int(bytes[1])
        let bgB = Int(bytes[2])
        let step = max(1, min(w, h) / 96)
        var nonBackground = 0
        var total = 0
        for y in stride(from: 0, to: h, by: step) {
            for x in stride(from: 0, to: w, by: step) {
                total += 1
                let offset = y * bpr + x * spp
                let dr = abs(Int(bytes[offset]) - bgR)
                let dg = abs(Int(bytes[offset + 1]) - bgG)
                let db = abs(Int(bytes[offset + 2]) - bgB)
                if max(dr, max(dg, db)) >= 10 {
                    nonBackground += 1
                }
            }
        }
        return (nonBackground, total)
    }
}

/// Dedicated-thread watchdog so a hung layout or fixture exits non-zero
/// instead of stranding a worker build.
private final class ComponentCaptureWatchdog: Sendable {
    private struct State {
        var done = false
        var index = 0
        var output = ""
    }

    private let timeout: TimeInterval
    private let totalJobs: Int
    private let state = OSAllocatedUnfairLock(initialState: State())

    init(timeout: TimeInterval, totalJobs: Int) {
        self.timeout = timeout
        self.totalJobs = totalJobs
    }

    func update(index: Int, output: String) {
        state.withLock {
            $0.index = index
            $0.output = output
        }
    }

    func cancel() {
        state.withLock { $0.done = true }
    }

    func start() {
        guard timeout > 0 else { return }
        Thread.detachNewThread { [self] in
            Thread.sleep(forTimeInterval: timeout)
            let snapshot: (timedOut: Bool, index: Int, output: String) = state.withLock {
                if $0.done { return (false, $0.index, $0.output) }
                $0.done = true
                return (true, $0.index, $0.output)
            }
            guard snapshot.timedOut else { return }
            let current = min(snapshot.index + 1, max(1, totalJobs))
            let output = snapshot.output.isEmpty ? "unknown output" : snapshot.output
            fputs(
                "component_capture: timed out after \(Int(timeout))s at capture "
                    + "\(current)/\(totalJobs) (\(output)); exiting non-zero\n",
                stderr
            )
            exit(1)
        }
    }
}
