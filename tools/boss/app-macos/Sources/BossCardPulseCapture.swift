import AppKit
import SwiftUI

/// A time series of the real card while worker text changes, plus symbol controls.
@MainActor
enum BossCardPulseCapture {
    private static var window: NSWindow?

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let host = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 720, height: 460),
                            styleMask: [.titled], backing: .buffered, defer: false)
        host.contentView = NSHostingView(rootView: PulseScene())
        window = host
        Task { @MainActor in
            do {
                for frame in 0..<24 {
                    try await Task.sleep(for: .milliseconds(250))
                    let url = URL(fileURLWithPath: path).deletingPathExtension()
                    try BossWindowCapture.captureWindow(host, to: "\(url.path)-\(frame).png")
                }
                NSApp.terminate(nil)
            } catch {
                fputs("Card pulse capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private struct PulseScene: View {
        @State private var update = 0
        @Environment(\.accessibilityReduceMotion) private var reduceMotion

        var body: some View {
            VStack(alignment: .leading, spacing: 24) {
                Text("Worker pulse · live update \(update)").font(.title2)
                HStack(alignment: .top, spacing: 24) {
                    WorkBoardCardView(snapshot: BossCardStatusCapture.snapshot(
                        6, liveStatus: "Grepping for result \(update)"
                    ), onFocusAgent: { _ in }, onOpenTerminal: {})
                        .frame(width: 320)
                    VStack(alignment: .leading, spacing: 20) {
                        Text("All progress statuses")
                        WorkBoardCardStatusRow(statuses: progressStatuses)
                        Text("System Reduce Motion: \(reduceMotion ? "on" : "off")")
                    }
                }
                HStack(spacing: 32) {
                    control("Default pulse", whole: false)
                    control("Whole symbol", whole: true)
                }
                Text("Controls: worker / review; unchanged identity and active state")
                    .font(.caption)
            }
            .padding(24)
            .frame(width: 720, height: 460, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
            .task {
                while !Task.isCancelled {
                    do { try await Task.sleep(for: .milliseconds(400)) } catch { return }
                    update += 1
                }
            }
        }

        private var progressStatuses: [WorkCardStatus] {
            let symbols = ["clock", "brain", "arrow.triangle.branch",
                           "person.crop.circle.fill", "arrow.triangle.2.circlepath"]
            return zip(WorkCardStatus.Kind.allCases, symbols).map { kind, symbol in
                WorkCardStatus(id: kind, tone: .progress, symbol: symbol, summary: kind.rawValue)
            }
        }

        private func control(_ title: String, whole: Bool) -> some View {
            VStack(alignment: .leading) {
                Text(title)
                HStack(spacing: 24) {
                    ForEach(["person.crop.circle.fill", "brain"], id: \.self) { symbol in
                        Image(systemName: symbol)
                            .font(.system(size: 32))
                            .foregroundStyle(.blue)
                            .symbolEffect(whole ? .pulse.wholeSymbol : .pulse, options: .repeating)
                    }
                }
            }
        }
    }
}
