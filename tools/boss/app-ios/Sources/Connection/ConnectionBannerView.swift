import BossClientKit
import BossClientProtocol
import SwiftUI

/// Inline copy for the engine-status banner. Hidden when the stream is live
/// and the engine is healthy with dispatch running.
enum ConnectionBanner: Equatable {
    case hidden
    case info(String)
    case warning(String)
    case error(String)

    init(status: StreamStatus, engine: Boss_Client_V1_EngineStatus?, engineName: String) {
        switch status {
        case .idle, .connecting:
            self = .info("Connecting to \(engineName)…")
        case .live:
            self = Self.live(engine, engineName: engineName)
        case .unauthorized:
            self = .error("This device was unpaired from the engine.")
        case .upgradeRequired(let message):
            self = .error(message)
        case .failed(let message):
            self = .error(message.isEmpty ? "Lost the connection to \(engineName)." : message)
        }
    }

    private static func live(_ engine: Boss_Client_V1_EngineStatus?, engineName: String) -> ConnectionBanner {
        guard let engine else {
            return .info("Connected to \(engineName).")
        }
        if engine.dispatchPaused {
            return .warning("Dispatch is paused on \(engineName).")
        }
        switch engine.health {
        case .healthy, .unspecified, .UNRECOGNIZED(_):
            if engine.healthMessage.isEmpty {
                return .hidden
            }
            return .info(engine.healthMessage)
        case .degraded:
            let message = engine.healthMessage.isEmpty
                ? "\(engineName) is degraded."
                : engine.healthMessage
            return .warning(message)
        }
    }

    var text: String? {
        switch self {
        case .hidden: nil
        case .info(let text), .warning(let text), .error(let text): text
        }
    }
}

struct ConnectionBannerView: View {
    let banner: ConnectionBanner

    var body: some View {
        if let text = banner.text {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: symbol)
                Text(text)
                    .font(.subheadline)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .foregroundStyle(foreground)
            .background(background, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .padding(.horizontal)
            .padding(.top, 8)
            .accessibilityElement(children: .combine)
            .accessibilityLabel(text)
        }
    }

    private var symbol: String {
        switch banner {
        case .hidden: "checkmark.circle"
        case .info: "antenna.radiowaves.left.and.right"
        case .warning: "exclamationmark.triangle.fill"
        case .error: "xmark.octagon.fill"
        }
    }

    private var foreground: Color {
        switch banner {
        case .hidden, .info: Color.primary
        case .warning: Color.orange
        case .error: Color.red
        }
    }

    private var background: Color {
        switch banner {
        case .hidden: Color.clear
        case .info: Color.secondary.opacity(0.15)
        case .warning: Color.orange.opacity(0.15)
        case .error: Color.red.opacity(0.12)
        }
    }
}
