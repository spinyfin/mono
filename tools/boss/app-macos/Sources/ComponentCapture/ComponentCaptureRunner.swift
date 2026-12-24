import AppKit
import Foundation
import SwiftUI

/// Headless CLI entry point for `//tools/boss/app-macos:component_capture`.
///
/// Renders registered SwiftUI views in real, non-presented `NSWindow`s via
/// `cacheDisplay` — no `.app` bundle, no Gatekeeper verification, no engine
/// launch, and real `NSScrollView` layout geometry.
public enum BossComponentCaptureCLI {
    @MainActor
    public static func run() {
        // Taken before isolation: `boss attach` needs the inherited values.
        let inherited = ProcessInfo.processInfo.environment
        isolateEnvironment()
        let code = execute(arguments: Swift.CommandLine.arguments, environment: inherited)
        exit(code)
    }

    /// Point this process away from any live Boss instance, whatever it
    /// inherited, before any app code reads the environment. A non-production
    /// socket marks the instance isolated (no update-log writes, private
    /// defaults), autostart is off, and an inherited events socket is dropped.
    private static func isolateEnvironment() {
        setenv("BOSS_ENGINE_AUTOSTART", "0", 1)
        setenv("BOSS_SOCKET_PATH", "/tmp/boss-component-capture-\(UUID().uuidString).sock", 1)
        unsetenv("BOSS_EVENTS_SOCKET")
    }

    @MainActor
    static func execute(arguments: [String], environment: [String: String]) -> Int32 {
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
        case .runPlan(let path, let timeoutOverride, let attach):
            do {
                var plan = try ComponentCapturePlan.load(path: path)
                if let timeoutOverride { plan.timeout = timeoutOverride }
                return run(plan, attach: attach, environment: environment)
            } catch {
                fputs("component_capture: \(error)\n", stderr)
                return 1
            }
        case .runSingle(let entry, let timeoutOverride, let attach):
            let plan = ComponentCapturePlan(entries: [entry], timeout: timeoutOverride)
            return run(plan, attach: attach, environment: environment)
        }
    }

    /// Render the plan and, in attach mode, attach the results. Everything is
    /// rendered before anything is attached, so a failed render attaches nothing.
    @MainActor
    private static func run(
        _ plan: ComponentCapturePlan,
        attach options: ComponentCaptureAttachOptions?,
        environment: [String: String]
    ) -> Int32 {
        guard let options else { return runPlan(plan) }
        var listed: [String] = []
        do {
            let attachments = try ComponentCaptureAttach.attachments(for: plan.jobs, prefix: options.captionPrefix)
            if !options.dryRun {
                _ = try ComponentCaptureAttach.bossBinary(environment: environment)
            }
            let status = runPlan(plan)
            guard status == 0 else { return status }
            for attachment in attachments {
                if options.dryRun {
                    print("dry run: would attach \(attachment.path) as '\(attachment.caption)'")
                    listed.append(attachment.caption)
                } else {
                    listed.append(try ComponentCaptureAttach.attach(attachment, environment: environment))
                    print("attached \(attachment.path)")
                }
                fflush(stdout)
            }
        } catch {
            fputs("component_capture: \(error)\n", stderr)
            if !listed.isEmpty {
                fputs("component_capture: \(listed.count) image(s) were attached before the failure\n", stderr)
            }
            return 1
        }
        print("\nPR-body block:\n")
        print(ComponentCaptureAttach.markdownBlock(captions: listed))
        return 0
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
        let watchdog = CaptureWatchdog(total: jobs.count)
        watchdog.arm(timeout: timeout) { message in
            fputs("component_capture: \(message)\n", stderr)
            exit(1)
        }
        defer { watchdog.markDone() }

        do {
            for (index, job) in jobs.enumerated() {
                watchdog.update(index: index, output: job.output)
                let result = try ComponentCaptureRenderer.render(job, progress: watchdog)
                let stateLabel = job.state ?? "default"
                print(
                    "captured \(job.component) (\(stateLabel), \(job.appearance.rawValue)) -> "
                        + "\(job.output) (\(result.pixelsWide)x\(result.pixelsHigh) px)"
                )
                print("  timing: \(watchdog.currentTimingSummary())")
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
      bazel run //tools/boss/app-macos:component_capture -- --plan /tmp/capture-plan.json --attach [--caption-prefix <text>] [--dry-run]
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
      --attach                  Attach every PNG with `$BOSS_BIN attach` and print the PR-body block
      --caption-prefix <text>   Start each attached caption with this text (e.g. Before, After)
      --dry-run                 With --attach: render and print captions and the block, attach nothing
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
    case unsupportedState(String, component: String, supported: [String])
    case missingAppearance(String)
    case emptyBounds
    case bitmapFailed
    case blankImage(output: String, width: Int, height: Int, nonBlankFraction: Double)
    case writeFailed(path: String, underlying: String)

    var description: String {
        switch self {
        case .unknownComponent(let name, let available):
            return "unknown component '\(name)'; available scenes: \(available.joined(separator: ", "))"
        case .unsupportedState(let state, let component, let supported):
            return "component '\(component)' has no state '\(state)'; supported states: "
                + supported.joined(separator: ", ")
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
    /// `progress` receives each phase, so a timeout can say where time went.
    static func render(
        _ job: ComponentCaptureJob,
        progress: CaptureWatchdog? = nil
    ) throws -> ComponentCaptureResult {
        guard let scene = ComponentCaptureRegistry.scene(named: job.component) else {
            throw ComponentCaptureRenderError.unknownComponent(
                job.component,
                available: ComponentCaptureRegistry.scenes.map(\.name)
            )
        }
        if let state = job.state, !scene.supports(state: state) {
            throw ComponentCaptureRenderError.unsupportedState(state, component: scene.name, supported: scene.states)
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
            appearance: job.appearance,
            noteProgress: { progress?.note($0) }
        )

        progress?.enter(phase: "mount")
        NSApp.appearance = nsAppearance
        let contentView = try scene.makeView(context)
        let rootView = contentView
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
            .environment(\.colorScheme, job.appearance.colorScheme)

        let window = scene.makeWindow?(context) ?? NSWindow(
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

        progress?.enter(phase: "settle")
        settle(view: targetView, appearance: nsAppearance, duration: job.after)
        if job.expandDisclosures {
            BossDisclosureCapture.expandAllCollapsedDisclosures(in: window)
            settle(view: targetView, appearance: nsAppearance, duration: max(0.1, job.after))
        }

        if let prepareCapture = scene.prepareCapture {
            progress?.enter(phase: "drive fixture")
            try prepareCapture(targetView, context)
        }
        progress?.enter(phase: "draw")
        let rep = try captureBitmap(of: targetView, appearance: nsAppearance,
                                    layoutBeforeCapture: scene.prepareCapture == nil)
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
            // Not `.atomic`: that stages the file in the per-user temp directory,
            // which the test sandbox does not let this tool write.
            try pngData.write(to: outputURL)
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
        appearance: NSAppearance,
        layoutBeforeCapture: Bool
    ) throws -> NSBitmapImageRep {
        let bounds = view.bounds
        guard bounds.width > 1, bounds.height > 1 else {
            throw ComponentCaptureRenderError.emptyBounds
        }
        var captured: NSBitmapImageRep?
        appearance.performAsCurrentDrawingAppearance {
            // A dynamic fixture owns its final layout tick: another pass here
            // can repair the transient state it was specifically asked to show.
            if layoutBeforeCapture { view.layoutSubtreeIfNeeded() }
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
