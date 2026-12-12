import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class AutomationsSidebarToggleTests: XCTestCase {
    private func withDefaults(_ body: (UserDefaults) -> Void) {
        let name = "automations-sidebar-tests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        defer { defaults.removePersistentDomain(forName: name) }
        body(defaults)
    }

    private func model(_ defaults: UserDefaults) -> ChatViewModel {
        ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock", defaults: defaults)
    }

    private func seedAutomations(_ model: ChatViewModel) {
        let product = WorkProduct(
            id: "Alpha", name: "Alpha", slug: "alpha", description: "",
            repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: ""
        )
        model.products = [product]
        model.selectedWorkProductID = product.id
        model.automationsByProductID[product.id] = [
            AppAutomation(
                id: "auto-1", shortID: 7, productID: product.id,
                name: "Nightly triage", repoRemoteURL: nil,
                trigger: .schedule(cron: "0 0 * * *", timezone: "UTC"),
                standingInstruction: "Triage stale reviews.",
                openTaskLimit: 3, catchUpWindowSecs: nil, enabled: true,
                createdVia: "ui", createdAt: "", updatedAt: "",
                lastFiredAt: nil, lastOutcome: nil, nextDueAt: nil
            ),
        ]
        model.automationsFetchStateByProductID[product.id] = .loaded
        model.selectedAutomationID = "auto-1"
    }

    func testToolbarToggleKeepsWorkGeometryStableOnAutomations() {
        withDefaults { defaults in
            let model = model(defaults)
            for workHidden in [false, true] {
                model.isWorkSidebarHidden = workHidden
                model.isAutomationsSidebarHidden = false
                model.setNavigationMode(.automations, refreshWorkOnEntry: false)
                let workVisibility: NavigationSplitViewVisibility = workHidden ? .detailOnly : .all
                model.toggleCurrentSidebar()
                XCTAssertTrue(model.isAutomationsSidebarHidden)
                XCTAssertEqual(model.isWorkSidebarHidden, workHidden)
                XCTAssertEqual(model.workColumnVisibility.wrappedValue, workVisibility)
                model.toggleCurrentSidebar()
                XCTAssertFalse(model.isAutomationsSidebarHidden)
                XCTAssertEqual(model.workColumnVisibility.wrappedValue, workVisibility)

                model.setNavigationMode(.work, refreshWorkOnEntry: false)
                model.toggleCurrentSidebar()
                XCTAssertEqual(model.isWorkSidebarHidden, !workHidden)
                XCTAssertFalse(model.isAutomationsSidebarHidden)
            }
        }
    }

    func testToolbarToggleRoutesToEachPageAndDoesNothingOnAgents() {
        withDefaults { defaults in
            let model = model(defaults)
            model.setNavigationMode(.designs, refreshWorkOnEntry: false)
            model.toggleCurrentSidebar()
            XCTAssertTrue(model.isDesignsSidebarHidden)
            XCTAssertFalse(model.isIdeasSidebarHidden)
            model.setNavigationMode(.ideas, refreshWorkOnEntry: false)
            model.toggleCurrentSidebar()
            XCTAssertTrue(model.isIdeasSidebarHidden)
            XCTAssertTrue(model.isDesignsSidebarHidden)
            model.setNavigationMode(.agents, refreshWorkOnEntry: false)
            model.toggleCurrentSidebar()
            XCTAssertFalse(model.isWorkSidebarHidden)
            XCTAssertFalse(model.isAutomationsSidebarHidden)
            XCTAssertTrue(model.isDesignsSidebarHidden)
            XCTAssertTrue(model.isIdeasSidebarHidden)
            model.setNavigationMode(.designs, refreshWorkOnEntry: false)
            model.toggleCurrentSidebar()
            XCTAssertFalse(model.isDesignsSidebarHidden)
            XCTAssertTrue(model.isIdeasSidebarHidden)
        }
    }

    func testAgentsCollapsesWorkSplitWithoutMutatingWorkSidebarState() {
        withDefaults { defaults in
            let model = model(defaults)
            model.isWorkSidebarHidden = false
            model.setNavigationMode(.work, refreshWorkOnEntry: false)
            XCTAssertEqual(model.workColumnVisibility.wrappedValue, .all)

            model.setNavigationMode(.agents, refreshWorkOnEntry: false)
            XCTAssertEqual(model.workColumnVisibility.wrappedValue, .detailOnly)
            XCTAssertFalse(model.isWorkSidebarHidden)

            model.toggleCurrentSidebar()
            XCTAssertFalse(model.isWorkSidebarHidden)
            XCTAssertEqual(model.workColumnVisibility.wrappedValue, .detailOnly)

            model.setNavigationMode(.work, refreshWorkOnEntry: false)
            XCTAssertEqual(model.workColumnVisibility.wrappedValue, .all)
            XCTAssertFalse(model.isWorkSidebarHidden)

            model.isWorkSidebarHidden = true
            model.setNavigationMode(.agents, refreshWorkOnEntry: false)
            XCTAssertEqual(model.workColumnVisibility.wrappedValue, .detailOnly)
            XCTAssertTrue(model.isWorkSidebarHidden)
            model.setNavigationMode(.work, refreshWorkOnEntry: false)
            XCTAssertEqual(model.workColumnVisibility.wrappedValue, .detailOnly)
            XCTAssertTrue(model.isWorkSidebarHidden)
        }
    }

    func testAutomationsSidebarVisibilitySurvivesRelaunch() {
        let name = "automations-sidebar-relaunch.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        defer { defaults.removePersistentDomain(forName: name) }
        let first = model(defaults)
        first.isAutomationsSidebarHidden = true
        let relaunched = model(UserDefaults(suiteName: name)!)
        XCTAssertTrue(relaunched.isAutomationsSidebarHidden)
        relaunched.isAutomationsSidebarHidden = false
        XCTAssertFalse(model(UserDefaults(suiteName: name)!).isAutomationsSidebarHidden)
    }

    func testAutomationsViewHidesListWhenSidebarIsCollapsed() {
        withDefaults { defaults in
            let model = model(defaults)
            seedAutomations(model)
            model.setNavigationMode(.automations, refreshWorkOnEntry: false)
            let host = NSHostingView(
                rootView: AutomationsView(model: model).frame(width: 900, height: 560)
            )
            host.frame = NSRect(x: 0, y: 0, width: 900, height: 560)
            host.layoutSubtreeIfNeeded()

            XCTAssertTrue(
                containsOutlineList(host),
                "sidebar list must be in the tree while expanded\n\(dumpTree(host))"
            )

            let divider = findDivider(host)
            XCTAssertNotNil(divider)
            XCTAssertEqual(divider?.currentWidth, 300)
            XCTAssertEqual(divider?.convert(.zero, to: host).x ?? 0, 300, accuracy: 1)
            divider?.onWidthChanged?(360)
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(findDivider(host)?.currentWidth, 360)
            XCTAssertEqual(findDivider(host)?.convert(.zero, to: host).x ?? 0, 360, accuracy: 1)
            XCTAssertEqual(defaults.double(forKey: "boss.automations.sidebarWidth"), 360)

            model.toggleCurrentSidebar()
            host.layoutSubtreeIfNeeded()
            XCTAssertNil(findDivider(host))

            XCTAssertFalse(
                containsOutlineList(host),
                "sidebar list must leave the tree when the toggle collapses it\n\(dumpTree(host))"
            )
        }
    }

    private func findDivider(_ view: NSView) -> ResizeDividerView? {
        if let divider = view as? ResizeDividerView { return divider }
        return view.subviews.lazy.compactMap { self.findDivider($0) }.first
    }

    func testSidebarDividerDragDirectionAndLimits() {
        let divider = ResizeDividerView()
        divider.minWidth = 240
        divider.maxWidth = 400
        divider.currentWidth = 300
        divider.growsToRight = true
        var width: CGFloat = 300
        divider.onWidthChanged = { width = $0 }
        func event(_ type: NSEvent.EventType, x: CGFloat) -> NSEvent {
            NSEvent.mouseEvent(with: type, location: NSPoint(x: x, y: 0),
                               modifierFlags: [], timestamp: 0, windowNumber: 0,
                               context: nil, eventNumber: 0, clickCount: 1, pressure: 1)!
        }
        divider.mouseDown(with: event(.leftMouseDown, x: 300))
        divider.mouseDragged(with: event(.leftMouseDragged, x: 350))
        XCTAssertEqual(width, 350)
        divider.mouseDragged(with: event(.leftMouseDragged, x: 600))
        XCTAssertEqual(width, 400)
        divider.mouseDragged(with: event(.leftMouseDragged, x: 100))
        XCTAssertEqual(width, 240)
        divider.mouseUp(with: event(.leftMouseUp, x: 100))
    }

    private func containsOutlineList(_ view: NSView) -> Bool {
        if String(describing: type(of: view)).contains("OutlineList") { return true }
        return view.subviews.contains { containsOutlineList($0) }
    }

    private func dumpTree(_ view: NSView, indent: String = "") -> String {
        var line = "\(indent)\(type(of: view))\n"
        for child in view.subviews {
            line += dumpTree(child, indent: indent + "  ")
        }
        return line
    }
}
