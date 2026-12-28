import SwiftUI

/// The Window menu's secondary-window entries, laid out from the same table
/// the app's menu is built from (`SecondaryWindowMenu.entries`). A menu cannot
/// be captured headlessly, so this shows the titles and shortcuts the menu has.
@MainActor
enum WindowMenuComponentScene {
    static let scene = ComponentCaptureScene(
        name: "window-menu",
        summary: "Window menu entries for the secondary windows, with shortcuts",
        defaultSize: CGSize(width: 320, height: 300),
        states: ["menu"],
        makeView: { context in
            AnyView(makeView(size: context.size))
        }
    )

    static func makeView(size: CGSize) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            Text("Window").font(.headline).padding(.horizontal, 14).padding(.bottom, 8)
            ForEach(SecondaryWindowMenu.entries) { entry in
                HStack {
                    Text(entry.title)
                    Spacer()
                    Text(entry.shortcutLabel).foregroundStyle(.secondary)
                }
                .padding(.horizontal, 14).padding(.vertical, 4)
                .accessibilityIdentifier("window-menu-" + entry.windowID)
            }
        }
        .padding(.vertical, 12)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
