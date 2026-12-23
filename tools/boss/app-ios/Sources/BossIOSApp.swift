import BossClientKit
import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

#if os(iOS)
/// Entry point for the Boss iOS app bundle.
@main
struct BossIOSApp: App {
    @State private var model: AppModel
    @State private var capture: SimulatorCapture?
    @Environment(\.scenePhase) private var scenePhase

    init() {
        if let capture = SimulatorCapture.parse(ProcessInfo.processInfo.arguments) {
            let model = capture.makeModel()
            model.start()
            _model = State(initialValue: model)
            _capture = State(initialValue: capture)
        } else {
            _model = State(initialValue: .live)
            _capture = State(initialValue: nil)
        }
    }

    var body: some Scene {
        WindowGroup {
            RootView(capture: capture)
                .environment(model)
                .environment(\.simulatorCaptureFlags, capture?.flags ?? SimulatorCaptureFlags())
                .preferredColorScheme(capture?.flags.colorScheme)
                .onOpenURL { url in
                    Task { await model.redeem(linkText: url.absoluteString) }
                }
        }
        .onChange(of: scenePhase) { _, phase in
            guard capture == nil else { return }
            model.handleScenePhase(phase)
        }
    }
}
#endif

struct RootView: View {
    @Environment(AppModel.self) private var model
    var capture: SimulatorCapture? = nil

    var body: some View {
        Group {
            switch model.screen {
            case .launching:
                ProgressView("Starting…")
                    .task { model.start() }
            case .pairing:
                PairingView(model: model)
            case .session:
                RootShellView(model: model)
            }
        }
        .task {
            await capture?.finishSetup(model)
        }
    }
}

extension AppModel {
    /// Production model: Keychain credentials, this iPhone's name, Universal Clipboard.
    @MainActor
    static var live: AppModel {
        AppModel(
            store: KeychainCredentialsStore(),
            identity: AppModel.currentIdentity,
            deviceName: liveDeviceName,
            clipboard: liveClipboard
        )
    }

    private static var liveDeviceName: String {
#if canImport(UIKit)
        UIDevice.current.name
#else
        "iPhone"
#endif
    }

    private static var liveClipboard: () -> String? {
        {
#if canImport(UIKit)
            UIPasteboard.general.string
#else
            nil
#endif
        }
    }
}
