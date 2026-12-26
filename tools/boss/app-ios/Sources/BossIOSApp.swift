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
    @Environment(\.scenePhase) private var scenePhase
    private let captureFlags: SimulatorCaptureFlags
    /// Non-nil only when launched with a Simulator screenshot fixture.
    private let captureSetup: (@MainActor (AppModel) async -> Void)?

    init() {
#if targetEnvironment(simulator)
        if let capture = SimulatorCapture.parse(ProcessInfo.processInfo.arguments) {
            let model = capture.makeModel()
            model.start()
            _model = State(initialValue: model)
            captureFlags = capture.flags
            captureSetup = { await capture.finishSetup($0) }
            return
        }
#endif
        _model = State(initialValue: .live)
        captureFlags = SimulatorCaptureFlags()
        captureSetup = nil
    }

    var body: some Scene {
        WindowGroup {
            RootView(setup: captureSetup)
                .environment(model)
                .environment(\.simulatorCaptureFlags, captureFlags)
                .preferredColorScheme(captureFlags.colorScheme)
                .captureDynamicType(captureFlags.dynamicTypeSize)
        }
        .onChange(of: scenePhase) { _, phase in
            guard captureSetup == nil else { return }
            model.handleScenePhase(phase)
        }
    }
}
#endif

struct RootView: View {
    @Environment(AppModel.self) private var model
    var setup: (@MainActor (AppModel) async -> Void)? = nil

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
            await setup?(model)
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
