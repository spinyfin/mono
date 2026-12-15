import AppKit
import SwiftUI

/// Render engine-generated condition fixtures through the operational health view.
@MainActor
enum BossConditionsCapture {
    private static var window: NSWindow?

    static func start(path: String, fixture: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        do {
            let (conditions, enabled) = try loadFixture(fixture)
            // Frame sparse states around their content instead of a mostly empty canvas.
            let height: CGFloat
            switch conditions.count {
            case 0: height = 220
            case 1: height = 480
            default: height = 760
            }
            let size = BossCaptureArgs.shared.captureSize ?? CGSize(width: 880, height: height)
            let model = ChatViewModel(paths: BossEnginePaths.production())
            model.engineConditions = conditions
            model.engineConditionsEnabled = enabled
            let content = CIHealthView().environmentObject(model)
                .frame(width: size.width, height: size.height)
            let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                                         styleMask: [.titled], backing: .buffered, defer: false)
            captureWindow.contentView = NSHostingView(rootView: content)
            BossCaptureWindowConfiguration.prepare(captureWindow)
            window = captureWindow
            captureWindow.contentView?.layoutSubtreeIfNeeded()
            DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
                do {
                    captureWindow.contentView?.layoutSubtreeIfNeeded()
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("Conditions capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        } catch {
            fputs("Conditions fixture failed: \(error)\n", stderr)
            exit(1)
        }
    }

    /// Accepts `{"conditions":[...],"enabled":true}` or a top-level JSON array of conditions.
    static func loadFixture(_ fixture: String) throws -> (conditions: [EngineCondition], enabled: Bool) {
        let data = try Data(contentsOf: URL(fileURLWithPath: fixture))
        let json = try JSONSerialization.jsonObject(with: data)
        let rows: [[String: Any]]
        let enabled: Bool
        if let payload = json as? [String: Any] {
            guard let nested = payload["conditions"] as? [[String: Any]] else {
                throw CocoaError(.fileReadCorruptFile)
            }
            rows = nested
            enabled = payload["enabled"] as? Bool ?? true
        } else if let array = json as? [[String: Any]] {
            rows = array
            enabled = true
        } else {
            throw CocoaError(.fileReadCorruptFile)
        }
        let conditions = rows.compactMap(EngineCondition.decode)
        guard conditions.count == rows.count else { throw CocoaError(.fileReadCorruptFile) }
        return (conditions, enabled)
    }
}
