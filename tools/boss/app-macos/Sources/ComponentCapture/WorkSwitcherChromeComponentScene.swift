import AppKit
import SwiftUI

/// Renders the real titlebar host against native AppKit buttons. Full-screen
/// style and reveal visibility are fixture inputs; no desktop window is shown.
@MainActor
enum WorkSwitcherChromeComponentScene {
    static let scene = ComponentCaptureScene(
        name: "work-switcher-chrome",
        summary: "Native sidebar picker chrome with hidden and revealed window buttons",
        defaultSize: CGSize(width: 900, height: 300),
        states: ["fullscreen-hidden", "fullscreen-revealed", "windowed"],
        makeWindow: { context in
            let window = SwitcherChromeFixtureWindow(
                contentRect: NSRect(origin: .zero, size: context.size),
                styleMask: [.titled, .closable, .miniaturizable, .resizable],
                backing: .buffered, defer: false
            )
            window.toolbar = NSToolbar(identifier: "switcher-chrome-fixture")
            window.toolbarStyle = .unified
            window.titleVisibility = .hidden
            for type in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
                window.standardWindowButton(type)?.isHidden = context.state == "fullscreen-hidden"
            }
            return window
        },
        prepareCapture: { view, context in
            guard let window = view.window as? SwitcherChromeFixtureWindow,
                  let split = WorkSwitcherTitlebarHost.outermostVerticalSplitView(in: window.contentView)
                    as? SwitcherChromeFixtureSplit else { return }
            // AppKit would otherwise hide the ordinary window's entire titlebar
            // when laying it out with a synthetic full-screen style mask.
            window.fixtureFullScreen = context.state != "windowed"
            split.host.layoutIfNeeded()
            window.fixtureFullScreen = false
        }
    ) { context in
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.products = [WorkProduct(id: "Boss", name: "Boss", slug: "boss", description: "",
                                     repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")]
        model.selectWorkProduct("Boss")
        model.presentationUpdates.flush()
        return AnyView(SwitcherChromeFixture(model: model, fullScreen: context.state != "windowed"))
    }
}

private final class SwitcherChromeFixtureWindow: NSWindow {
    var fixtureFullScreen = false
    override var styleMask: NSWindow.StyleMask {
        get { fixtureFullScreen ? super.styleMask.union(.fullScreen) : super.styleMask }
        set { super.styleMask = newValue }
    }
    // The harness never orders windows onto the desktop. Model only this
    // visibility bit so production geometry/ancestor checks still run.
    override var isVisible: Bool { true }
}

private struct SwitcherChromeFixture: NSViewRepresentable {
    let model: ChatViewModel
    let fullScreen: Bool

    func makeCoordinator() -> WorkSwitcherTitlebarHost { WorkSwitcherTitlebarHost() }

    func makeNSView(context: Context) -> SwitcherChromeFixtureSplit {
        let split = SwitcherChromeFixtureSplit()
        split.host = context.coordinator
        split.isVertical = true
        let sidebar = NSHostingView(rootView: VStack {
            if !fullScreen { WorkSwitcherSidebarHeader(model: model, productsOnly: true) }
            Text("Work").foregroundStyle(.secondary).padding()
            Spacer()
        }.frame(maxWidth: .infinity, alignment: .leading))
        split.addArrangedSubview(sidebar)
        split.addArrangedSubview(NSHostingView(rootView: Text("Work board").foregroundStyle(.secondary)))
        return split
    }

    func updateNSView(_ split: SwitcherChromeFixtureSplit, context: Context) {
        let host = context.coordinator
        DispatchQueue.main.async {
            split.setPosition(280, ofDividerAt: 0)
            host.update(window: split.window,
                        content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                        isPresented: fullScreen)
        }
    }

    static func dismantleNSView(_ view: SwitcherChromeFixtureSplit, coordinator: WorkSwitcherTitlebarHost) {
        coordinator.detach()
    }
}

private final class SwitcherChromeFixtureSplit: NSSplitView {
    var host = WorkSwitcherTitlebarHost()
}
