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
            window.toolbar = NSToolbar(identifier: "switcher-chrome-fixture-\(UUID().uuidString)")
            if context.arguments.contains("--hidden-toggle") {
                let delegate = SwitcherChromeToolbarDelegate()
                window.fixtureToolbarDelegate = delegate
                window.toolbar?.delegate = delegate
                window.toolbar?.insertItem(withItemIdentifier: NSToolbarItem.Identifier("boss.sidebarToggle"), at: 0)
            }
            window.toolbarStyle = .unified
            window.titleVisibility = .hidden
            for type in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
                window.standardWindowButton(type)?.isHidden = context.state == "fullscreen-hidden"
                    && !context.arguments.contains("--hidden-toggle")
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
            if context.arguments.contains("--hidden-toggle") {
                // Preserve the revealed toolbar geometry through the hide
                // transition, before AppKit's next window layout pass.
                for type in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
                    window.standardWindowButton(type)?.isHidden = context.state == "fullscreen-hidden"
                }
                window.toolbar?.items.first?.view?.isHidden = true
            }
            split.host.layoutIfNeeded()
            if let toggle = window.toolbar?.items.first?.view,
               let container = split.host.installedContainerView {
                print("switcher chrome: sidebar=\(split.arrangedSubviews[0].frame.width), "
                    + "header=\(container.frame.width), toggle=\(toggle.frame), hidden=\(toggle.isHidden)")
            }
            window.fixtureFullScreen = false
        }
    ) { context in
        let fixture = try context.fixtureFile.map {
            try JSONDecoder().decode(SwitcherChromeConfiguration.self, from: Data(contentsOf: URL(fileURLWithPath: $0)))
        } ?? SwitcherChromeConfiguration()
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.products = ["Boss", fixture.productName].enumerated().map { index, name in
            WorkProduct(id: index == 0 ? "Boss" : "long-product", name: name, slug: "product-\(index)",
                        description: "", repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")
        }
        model.selectWorkProduct("Boss")
        model.presentationUpdates.flush()
        return AnyView(SwitcherChromeFixture(model: model, fullScreen: context.state != "windowed",
                                            configuration: fixture))
    }
}

private struct SwitcherChromeConfiguration: Decodable {
    var sidebarWidth: CGFloat = 280
    var productName: String = "Boss"
}

private final class SwitcherChromeFixtureWindow: NSWindow {
    var fixtureFullScreen = false
    var fixtureToolbarDelegate: SwitcherChromeToolbarDelegate?
    override var styleMask: NSWindow.StyleMask {
        get { fixtureFullScreen ? super.styleMask.union(.fullScreen) : super.styleMask }
        set { super.styleMask = newValue }
    }
    // The harness never orders windows onto the desktop. Model only this
    // visibility bit so production geometry/ancestor checks still run.
    override var isVisible: Bool { true }
}

private final class SwitcherChromeToolbarDelegate: NSObject, NSToolbarDelegate {
    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [NSToolbarItem.Identifier("boss.sidebarToggle")]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        toolbarDefaultItemIdentifiers(toolbar)
    }

    func toolbar(_ toolbar: NSToolbar, itemForItemIdentifier identifier: NSToolbarItem.Identifier,
                 willBeInsertedIntoToolbar flag: Bool) -> NSToolbarItem? {
        let item = NSToolbarItem(itemIdentifier: identifier)
        item.view = NSHostingView(rootView: SidebarToolbarButton(isEnabled: true, action: {})
            .frame(width: 32, height: 28))
        return item
    }
}

private struct SwitcherChromeFixture: NSViewRepresentable {
    let model: ChatViewModel
    let fullScreen: Bool
    let configuration: SwitcherChromeConfiguration

    func makeCoordinator() -> WorkSwitcherTitlebarHost { WorkSwitcherTitlebarHost() }

    func makeNSView(context: Context) -> SwitcherChromeFixtureSplit {
        let split = SwitcherChromeFixtureSplit()
        split.host = context.coordinator
        split.isVertical = true
        let sidebar = NSHostingView(rootView: WorkSidebarView(model: model, showsSwitcherInSidebar: !fullScreen))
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
            // Exercise a live selection and divider resize on the installed host.
            model.selectWorkProduct("long-product")
            model.presentationUpdates.flush()
            split.setPosition(configuration.sidebarWidth, ofDividerAt: 0)
        }
    }

    static func dismantleNSView(_ view: SwitcherChromeFixtureSplit, coordinator: WorkSwitcherTitlebarHost) {
        coordinator.detach()
    }
}

private final class SwitcherChromeFixtureSplit: NSSplitView {
    var host = WorkSwitcherTitlebarHost()
}
