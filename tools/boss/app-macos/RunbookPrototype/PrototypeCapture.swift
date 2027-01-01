import AppKit
import Foundation
import SwiftUI

@MainActor
enum PrototypeCapture {
    struct CaptureSpec {
        let filename: String
        let runbookID: String
        let design: RunbookDesign
        let situation: RunbookSituation
        let appearance: PrototypeAppearance
        let showsBoardOverview: Bool
        let terminalPlacement: TerminalPlacement?
        let stageSampleCommand: Bool
        let showSelectionPreview: Bool
        let caption: String
    }

    static func run(output: URL) async throws {
        guard output.path.hasPrefix("/") else {
            throw PrototypeError("--capture requires an absolute output directory path")
        }
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        NSApplication.shared.setActivationPolicy(.prohibited)

        var specs: [CaptureSpec] = []
        let designSlug: [RunbookDesign: String] = [
            .inPlace: "1-in-place-list",
            .workbench: "2-split-workbench",
            .focusedGuide: "3-focused-guide",
            .splitLanes: "4-your-queue-vs-agents"
        ]

        // Required set: each of the 4 designs in situations 2 and 4, light and dark (16 screenshots).
        for design in RunbookDesign.allCases {
            let slug = designSlug[design] ?? "design"
            for situation in [RunbookSituation.halfDone, RunbookSituation.needsApproval] {
                let sitSlug = situation == .halfDone ? "sit2-half-done" : "sit4-needs-approval"
                let sitDesc = situation == .halfDone
                    ? "Situation 2 (Half done: checked steps, S4 marked done without check, S7 waiting for owner with Put in terminal & highlighted placeholder, S8 agent working, S9–S10 waiting on prerequisites)"
                    : "Situation 4 (Agent prepared outside-service change on S9 needing approval)"
                for appearance in PrototypeAppearance.allCases {
                    let appSlug = appearance.rawValue.lowercased()
                    specs.append(
                        CaptureSpec(
                            filename: "\(slug)-\(sitSlug)-\(appSlug).png",
                            runbookID: TestFlightFixture.runbookID,
                            design: design,
                            situation: situation,
                            appearance: appearance,
                            showsBoardOverview: false,
                            terminalPlacement: nil,
                            stageSampleCommand: false,
                            showSelectionPreview: false,
                            caption: "\(design.rawValue) — TestFlight \(sitDesc), \(appSlug) mode"
                        )
                    )
                }
            }
        }

        // Real GhosttyKit terminal placements (Below, Beside, Drawer) + selection Q&A privacy preview + remote host SSH session.
        specs.append(
            CaptureSpec(
                filename: "5-terminal-below-workbench-light.png",
                runbookID: TestFlightFixture.runbookID,
                design: .workbench,
                situation: .halfDone,
                appearance: .light,
                showsBoardOverview: false,
                terminalPlacement: .below,
                stageSampleCommand: true,
                showSelectionPreview: false,
                caption: "Real GhosttyKit terminal placed Below (Split Workbench) — S7 command staged at prompt without running and fill-in placeholder highlighted, light mode"
            )
        )
        specs.append(
            CaptureSpec(
                filename: "6-terminal-beside-in-place-dark.png",
                runbookID: CIWorkerFixture.runbookID,
                design: .inPlace,
                situation: .halfDone,
                appearance: .dark,
                showsBoardOverview: false,
                terminalPlacement: .beside,
                stageSampleCommand: true,
                showSelectionPreview: true,
                caption: "Real GhosttyKit terminal placed Beside (In-Place List, 47-step horza runbook) — Open session to horza staged without running and explicit Ask about selection privacy preview, dark mode"
            )
        )
        specs.append(
            CaptureSpec(
                filename: "7-terminal-drawer-split-lanes-light.png",
                runbookID: CIWorkerFixture.runbookID,
                design: .splitLanes,
                situation: .needsApproval,
                appearance: .light,
                showsBoardOverview: false,
                terminalPlacement: .drawer,
                stageSampleCommand: true,
                showSelectionPreview: false,
                caption: "Real GhosttyKit terminal as slide-up Drawer (Your Queue vs Agents, 47-step horza runbook) — J27 quarantine release approval pinned in owner queue with private terminal drawer open, light mode"
            )
        )
        specs.append(
            CaptureSpec(
                filename: "8-needs-attention-board-cards-light.png",
                runbookID: TestFlightFixture.runbookID,
                design: .workbench,
                situation: .halfDone,
                appearance: .light,
                showsBoardOverview: true,
                terminalPlacement: nil,
                stageSampleCommand: false,
                showSelectionPreview: false,
                caption: "Needs Attention board cards — how both runbooks appear as cards in Review ▸ Needs Attention and open directly to the step waiting on the owner, light mode"
            )
        )

        let pointSize = NSSize(width: 1_440, height: 940)
        var manifestLines: [String] = []

        for spec in specs {
            let wantsTerminal = spec.terminalPlacement != nil
            let store = RunbookStore(
                persistence: RunbookPersistence(backend: .inMemory),
                delayScale: 0,
                autoAdvanceInitialAgent: false,
                liveTerminalEnabled: wantsTerminal
            )
            store.appearance = spec.appearance
            store.selectDesign(spec.design)
            store.selectRunbook(spec.runbookID)
            store.selectSituation(spec.situation, for: spec.runbookID)
            store.showsNeedsAttentionOverview = spec.showsBoardOverview

            if let place = spec.terminalPlacement {
                store.terminal.setPlacement(place, for: spec.design)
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
