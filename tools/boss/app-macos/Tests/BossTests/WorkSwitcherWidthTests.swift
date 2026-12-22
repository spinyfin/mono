import AppKit
import SwiftUI
@testable import Boss
import XCTest

@MainActor
final class WorkSwitcherWidthTests: XCTestCase {
    func testWindowedHeaderKeepsPickerAndComposeUsableAcrossSelectionAndResize() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let model = ComponentCaptureContext.makeDisconnectedModel()
            model.products = ["Boss", "Boss product planning and release coordination"].map { name in
                WorkProduct(id: name, name: name, slug: name, description: "", repoRemoteURL: nil,
                            status: "active", createdAt: "", updatedAt: "")
            }
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 560, height: 60),
                                  styleMask: [.titled, .resizable], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            let hosting = NSHostingView(rootView: WorkSwitcherSidebarHeader(
                model: model, productsOnly: true, showsProductActions: true,
                isConnected: true, hasSelectedProduct: true
            ))
            window.contentView = hosting
            defer { window.close() }
            for product in model.products {
                model.selectWorkProduct(product.id)
                model.presentationUpdates.flush()
                for width: CGFloat in [560, 220, 560] {
                    window.setContentSize(NSSize(width: width, height: 60))
                    for _ in 0..<4 {
                        hosting.layoutSubtreeIfNeeded()
                        RunLoop.current.run(until: Date().addingTimeInterval(0.01))
                    }
                    let picker = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                        "work.recentSwitcher", in: hosting
                    ))
                    let compose = try XCTUnwrap(AccessibilityTestHelpers.findFirst(in: hosting) {
                        AccessibilityTestHelpers.role(of: $0) == "AXButton"
                            && AccessibilityTestHelpers.identifier(of: $0) != "work.recentSwitcher"
                    })
                    XCTAssertGreaterThan(try frame(of: picker).width, width - 60)
                    XCTAssertLessThanOrEqual(try frame(of: picker).maxX, try frame(of: compose).minX)
                    XCTAssertTrue(AccessibilityTestHelpers.performPress(compose))
                    guard let request = model.pendingWorkEditRequest, case .product(let edited) = request.item else {
                        return XCTFail("Compose must open the selected product")
                    }
                    XCTAssertEqual(edited.id, product.id)
                    model.pendingWorkEditRequest = nil
                }
            }
        }
    }

    func testTitlebarPickerUsesSidebarWidthAcrossSelectionResizeAndReveal() throws {
        try AccessibilityTestHelpers.withAccessibilityTree {
            let model = ComponentCaptureContext.makeDisconnectedModel()
            let names = ["Boss", "Boss product planning and release coordination"]
            model.products = names.map { name in
                WorkProduct(id: name, name: name, slug: name, description: "", repoRemoteURL: nil,
                            status: "active", createdAt: "", updatedAt: "")
            }
            model.selectWorkProduct(names[0])
            model.presentationUpdates.flush()
            let window = WidthFixtureWindow(
                contentRect: NSRect(x: 0, y: 0, width: 960, height: 300),
                styleMask: [.titled, .closable, .miniaturizable, .resizable],
                backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.toolbar = NSToolbar(identifier: "picker-width-test")
            let split = NSSplitView(frame: NSRect(x: 0, y: 0, width: 960, height: 300))
            split.isVertical = true
            split.addArrangedSubview(NSView())
            split.addArrangedSubview(NSView())
            window.contentView = split
            split.setPosition(560, ofDividerAt: 0)
            window.contentView?.superview?.layoutSubtreeIfNeeded()
            let host = WorkSwitcherTitlebarHost()
            defer {
                host.detach()
                window.close()
            }
            XCTAssertTrue(host.update(window: window,
                                      content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                                      isPresented: true))
            let container = try XCTUnwrap(host.installedContainerView)
            for name in names + [names[0]] {
                model.selectWorkProduct(name)
                model.presentationUpdates.flush()
                for width: CGFloat in [560, 220, 420, 560] {
                    split.setPosition(width, ofDividerAt: 0)
                    for revealed in [false, true, false] {
                        for type in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] {
                            window.standardWindowButton(type)?.isHidden = !revealed
                        }
                        window.fixtureFullScreen = true
                        host.layoutIfNeeded()
                        window.fixtureFullScreen = false
                        for _ in 0..<4 {
                            container.layoutSubtreeIfNeeded()
                            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
                        }
                        // Keep the synthetic style mask out of AppKit's window
                        // layout; sample the production host synchronously.
                        window.fixtureFullScreen = true
                        host.layoutIfNeeded()
                        container.layoutSubtreeIfNeeded()
                        window.fixtureFullScreen = false
                        let button = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier(
                            "work.recentSwitcher", in: container
                        ))
                        XCTAssertEqual(AccessibilityTestHelpers.label(of: button), "Switch product: \(name)")
                        let picker = try frame(of: button)
                        XCTAssertGreaterThan(picker.width, container.bounds.width - 60,
                                             "The picker must use the space left by the compose button")
                        XCTAssertLessThanOrEqual(picker.width, container.bounds.width)
                        XCTAssertEqual(container.hosting.frame, container.bounds,
                                       "Measuring the header must not leave the hosting view at its minimum width")
                        if !revealed {
                            XCTAssertEqual(container.frame.minX, 0, accuracy: 1)
                        } else {
                            XCTAssertGreaterThan(container.frame.minX, 0)
                        }
                    }
                }
            }
        }
    }

    private func frame(of node: NSObject) throws -> NSRect {
        let selector = NSSelectorFromString("accessibilityFrame")
        XCTAssertTrue(node.responds(to: selector))
        typealias Getter = @convention(c) (AnyObject, Selector) -> NSRect
        let getter = unsafeBitCast(node.method(for: selector), to: Getter.self)
        return getter(node, selector)
    }
}

private final class WidthFixtureWindow: NSWindow {
    var fixtureFullScreen = false
    override var styleMask: NSWindow.StyleMask {
        get { fixtureFullScreen ? super.styleMask.union(.fullScreen) : super.styleMask }
        set { super.styleMask = newValue }
    }
    override var isVisible: Bool { true }
}
