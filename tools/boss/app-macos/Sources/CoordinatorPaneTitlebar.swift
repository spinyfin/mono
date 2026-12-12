import AppKit
import SwiftUI

/// Coordinator pane titlebar: Picard portrait, name, background-coordinator
/// activity button, and the collapse control. Extracted so capture fixtures
/// render the same chrome as the live pane.
struct CoordinatorPaneTitlebar: View {
    let model: ChatViewModel
    let isCollapsed: Bool
    var now: Date? = nil
    let onToggleCollapsed: () -> Void

    var body: some View {
        VStack(spacing: 8) {
            HStack(alignment: .center, spacing: 10) {
                if let portrait = TrekIconAssets.coordinatorPortrait() {
                    Image(nsImage: portrait)
                        .resizable()
                        .interpolation(.none)
                        .aspectRatio(contentMode: .fit)
                        .frame(width: 28, height: 28)
                        .clipShape(RoundedRectangle(cornerRadius: 3, style: .continuous))
                } else {
                    Image(systemName: "person.crop.circle.badge.checkmark")
                        .foregroundStyle(Color.accentColor)
                        .font(.system(size: 13, weight: .semibold))
                        .frame(width: 22, height: 28)
                }

                if !isCollapsed {
                    Text("Picard")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(.primary)
                        .lineLimit(1)

                    Spacer(minLength: 8)

                    GatekeeperDigestTitlebarButton(model: model, now: now)
                } else {
                    Spacer(minLength: 0)
                }

                Button {
                    onToggleCollapsed()
                } label: {
                    Image(systemName: "sidebar.right")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 22, height: 22)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(isCollapsed ? "Expand Boss panel" : "Collapse Boss panel")
            }
            if isCollapsed {
                GatekeeperDigestTitlebarButton(model: model, now: now)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.regularMaterial)
        .overlay(alignment: .bottom) {
            Rectangle()
                .fill(Color(nsColor: .separatorColor).opacity(0.6))
                .frame(height: 0.5)
        }
    }
}
