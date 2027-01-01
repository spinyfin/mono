import AppKit
import Foundation
import SwiftUI

@MainActor
enum PrototypeCapture {
    struct CaptureSpec {
        let filename: String
        let runbookID: String
        let situation: RunbookSituation
        let appearance: PrototypeAppearance
        let showsBoardOverview: Bool
        let terminalPlacement: TerminalPlacement?
        let stageSampleCommand: Bool
        let showSelectionPreview: Bool
        let caption: String
        var terminalOutcome: Int? = nil
        var missingPrompt = false
        var banner: Banner? = nil
    }

    /// Staging banners reached by feeding the controller shell events, without a live surface.
    enum Banner: String, CaseIterable {
        case confirmation
        case nextLine = "next-line"

        var caption: String {
            switch self {
            case .confirmation: "Busy shell: nothing typed, Type it anyway offered"
            case .nextLine: "Line 1 of 2 typed, Put next line offered"
            }
        }
    }

    static func run(output: URL) async throws {
        guard output.path.hasPrefix("/") else {
            throw PrototypeError("--capture requires an absolute output directory path")
        }
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        NSApplication.shared.setActivationPolicy(.prohibited)

        var specs: [CaptureSpec] = []
        for runbook in [TestFlightFixture.definition, CIWorkerFixture.definition] {
            for situation in RunbookSituation.allCases {
                for appearance in PrototypeAppearance.allCases {
                    specs.append(CaptureSpec(
                        filename: "\(runbook.id)-situation-\(situation.rawValue)-\(appearance.rawValue).png",
                        runbookID: runbook.id, situation: situation, appearance: appearance,
                        showsBoardOverview: false, terminalPlacement: nil,
                        stageSampleCommand: false, showSelectionPreview: false,
                        caption: "Split Workbench — \(runbook.shortPickerTitle), \(situation.menuTitle), \(appearance.rawValue)"))
                }
            }
        }
        for appearance in PrototypeAppearance.allCases {
            for placement in TerminalPlacement.allCases {
                specs.append(CaptureSpec(
                    filename: "terminal-\(placement.rawValue)-\(appearance.rawValue).png",
                    runbookID: CIWorkerFixture.runbookID, situation: .halfDone, appearance: appearance,
                    showsBoardOverview: false, terminalPlacement: placement,
                    stageSampleCommand: true, showSelectionPreview: false,
                    caption: "Split Workbench — terminal \(placement.rawValue), \(appearance.rawValue); Beside uses minimum 340pt width"))
            }
            for exitCode in [0, 23] {
                specs.append(CaptureSpec(
                    filename: "command-exit-\(exitCode)-\(appearance.rawValue).png",
                    runbookID: TestFlightFixture.runbookID, situation: .halfDone, appearance: appearance,
                    showsBoardOverview: false, terminalPlacement: .below,
                    stageSampleCommand: false, showSelectionPreview: false,
                    caption: "Terminal exit \(exitCode) — \(appearance.rawValue); simulated success or step left open on failure",
                    terminalOutcome: exitCode))
            }
            specs.append(CaptureSpec(
                filename: "missing-prompt-\(appearance.rawValue).png",
                runbookID: TestFlightFixture.runbookID, situation: .halfDone, appearance: appearance,
                showsBoardOverview: false, terminalPlacement: .below,
                stageSampleCommand: false, showSelectionPreview: false,
                caption: "Missing shell prompt — \(appearance.rawValue); nothing typed, Copy offered",
                missingPrompt: true))
            for banner in Banner.allCases {
                specs.append(CaptureSpec(
                    filename: "banner-\(banner.rawValue)-\(appearance.rawValue).png",
                    runbookID: TestFlightFixture.runbookID, situation: .halfDone, appearance: appearance,
                    showsBoardOverview: false, terminalPlacement: .below,
                    stageSampleCommand: false, showSelectionPreview: false,
                    caption: "\(banner.caption) — \(appearance.rawValue)",
                    banner: banner))
            }
            specs.append(CaptureSpec(
                filename: "needs-attention-\(appearance.rawValue).png",
                runbookID: TestFlightFixture.runbookID, situation: .halfDone, appearance: appearance,
                showsBoardOverview: true, terminalPlacement: nil,
                stageSampleCommand: false, showSelectionPreview: false,
                caption: "Needs Attention cards — \(appearance.rawValue)"))
        }

        let pointSize = NSSize(width: 1_440, height: 940)
        var manifestLines: [String] = []

        for spec in specs {
            let wantsTerminal = spec.terminalPlacement != nil
            let store = RunbookStore(
                persistence: RunbookPersistence(backend: .inMemory),
                delayScale: 0,
                autoAdvanceInitialAgent: false,
                liveTerminalEnabled: wantsTerminal && spec.terminalOutcome == nil && !spec.missingPrompt
                    && spec.banner == nil
            )
            store.appearance = spec.appearance
            store.selectRunbook(spec.runbookID)
            store.selectSituation(spec.situation, for: spec.runbookID)
            store.showsNeedsAttentionOverview = spec.showsBoardOverview

            if let place = spec.terminalPlacement {
                store.terminal.setPlacement(place)
                store.terminal.sideWidth = 340
                if spec.stageSampleCommand {
                    if let remote = store.activeRunbook.remoteHostSession {
                        store.terminal.prepareRemoteSession(remote, currentStep: store.selectedStep)
                    } else if let cmdSnippet = store.selectedStep.snippets.first(where: \.isShellCommand) {
                        store.terminal.putInTerminal(
                            rawCommand: cmdSnippet.code,
                            label: cmdSnippet.label,
                            for: store.selectedStep
                        )
                    }
                }
                if spec.showSelectionPreview {
                    store.terminal.openSelectionQuestionPreview(
                        selectedText: "Self.KeyExpiry: \"2027-06-29T18:10:00Z\"\nPeer horza online via direct UDP",
                        for: store.selectedStep
                    )
                }
            }

            if let banner = spec.banner {
                store.terminal.emitOverride = { _ in }
                store.terminal.applyShellEvent("prompt")
                if banner == .confirmation {
                    store.terminal.applyShellEvent("running")
                }
                store.terminal.putInTerminal(
                    rawCommand: "echo first\necho second", label: "Multiline command", for: store.selectedStep)
            }
            if let exitCode = spec.terminalOutcome {
                store.terminal.emitOverride = { _ in }
                store.terminal.applyShellEvent("prompt")
                store.terminal.putInTerminal(rawCommand: "echo one", label: "Command", for: store.selectedStep)
                store.terminal.applyShellEvent("submitted")
                store.terminal.applyShellEvent("running")
                store.terminal.applyShellEvent(Substring("finished:\(exitCode)"))
            }
            if spec.missingPrompt {
                store.terminal.emitOverride = { _ in }
                store.terminal.readinessWait = .zero
                store.terminal.putInTerminal(
                    rawCommand: "echo first\necho second", label: "Multiline command", for: store.selectedStep)
            }

            let rep = try await renderRetina(
                RunbookPrototypeScreen(store: store),
                pointSize: pointSize,
                dark: spec.appearance == .dark,
                extraSettleMs: wantsTerminal ? 650 : 0,
                // A staged command is typed only after the shell's first prompt, which takes as
                // long as the owner's startup files do.
                isReady: {
                    guard let notice = store.terminal.stagedNotice else { return true }
                    return notice.typedCount > 0 || notice.confirmation != nil
                }
            )
            store.terminal.tearDownForTermination()

            let fileURL = output.appendingPathComponent(spec.filename)
            try writePNG(rep, to: fileURL)
            manifestLines.append("\(fileURL.path)\t\(spec.caption)")
            print("Captured \(spec.filename)")
        }

        let manifestURL = output.appendingPathComponent("attachments.tsv")
        try Data((manifestLines.joined(separator: "\n") + "\n").utf8).write(to: manifestURL)
        print("Wrote \(specs.count) captures and \(manifestURL.path)")
    }

    static func renderRetina<V: View>(
        _ view: V,
        pointSize: NSSize,
        dark: Bool,
        scale: CGFloat = 2.0,
        extraSettleMs: Int = 0,
        isReady: () -> Bool = { true }
    ) async throws -> NSBitmapImageRep {
        let appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        NSApplication.shared.appearance = appearance

        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: pointSize),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.appearance = appearance

        let host = NSHostingView(rootView: view)
        host.frame = NSRect(origin: .zero, size: pointSize)
        host.appearance = appearance
        window.contentView = host
        defer {
            window.contentView = nil
            window.close()
        }

        for _ in 0..<5 {
            try await Task.sleep(for: .milliseconds(45))
            host.layoutSubtreeIfNeeded()
        }
        // Bounded: the terminal itself gives up and asks after `readinessWait`.
        for _ in 0..<200 where !isReady() {
            try await Task.sleep(for: .milliseconds(50))
        }
        if extraSettleMs > 0 {
            try await Task.sleep(for: .milliseconds(extraSettleMs))
            host.layoutSubtreeIfNeeded()
        }

        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: Int(pointSize.width * scale),
            pixelsHigh: Int(pointSize.height * scale),
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ) else {
            throw PrototypeError("Failed to allocate bitmap buffer")
        }
        rep.size = pointSize

        appearance?.performAsCurrentDrawingAppearance {
            host.cacheDisplay(in: host.bounds, to: rep)
        }
        return rep
    }

    private static func writePNG(_ rep: NSBitmapImageRep, to url: URL) throws {
        guard let png = rep.representation(using: .png, properties: [:]) else {
            throw PrototypeError("Failed to encode PNG for \(url.lastPathComponent)")
        }
        try png.write(to: url)
    }
}
