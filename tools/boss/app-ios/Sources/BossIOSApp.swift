import BossClientKit
import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

#if os(iOS)
/// Entry point for the Boss iOS app bundle.
@main
struct BossIOSApp: App {
    @State private var model = AppModel.live
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(model)
                .onOpenURL { url in
                    Task { await model.redeem(linkText: url.absoluteString) }
                }
        }
        .onChange(of: scenePhase) { _, phase in
            model.handleScenePhase(phase)
        }
    }
}
#endif

struct RootView: View {
    @Environment(AppModel.self) private var model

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
