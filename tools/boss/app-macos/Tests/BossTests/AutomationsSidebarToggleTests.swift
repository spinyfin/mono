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

    func testOneEnabledToggleOnAutomationsFlipsListVisibility() {
        withDefaults { defaults in
            let model = model(defaults)
            seedAutomations(model)
            model.setNavigationMode(.automations, refreshWorkOnEntry: false)

            XCTAssertTrue(WindowSidebarChrome.keepsWorkSplitSidebarToggle(.automations))
            XCTAssertFalse(WindowSidebarChrome.disablesWorkSplitView(.automations))
            XCTAssertTrue(model.isSidebarToggleEnabled)
            XCTAssertFalse(model.isCurrentSidebarHidden)
            XCTAssertFalse(model.isAutomationsSidebarHidden)

            model.toggleCurrentSidebar()
            XCTAssertTrue(model.isCurrentSidebarHidden)
            XCTAssertTrue(model.isAutomationsSidebarHidden)
            XCTAssertFalse(model.isWorkSidebarHidden)

            model.toggleCurrentSidebar()
            XCTAssertFalse(model.isAutomationsSidebarHidden)
            XCTAssertTrue(model.isSidebarToggleEnabled)
        }
    }

    func testAutomationsCollapseDoesNotHideWorkSidebar() {
        withDefaults { defaults in
            let model = model(defaults)
            model.setNavigationMode(.work, refreshWorkOnEntry: false)
            XCTAssertTrue(WindowSidebarChrome.keepsWorkSplitSidebarToggle(.work))
            XCTAssertTrue(model.isSidebarToggleEnabled)
            model.isWorkSidebarHidden = true
            model.setNavigationMode(.automations, refreshWorkOnEntry: false)
            XCTAssertFalse(model.isAutomationsSidebarHidden)
            XCTAssertTrue(model.isWorkSidebarHidden)
            model.toggleCurrentSidebar()
            XCTAssertTrue(model.isAutomationsSidebarHidden)
            XCTAssertTrue(model.isWorkSidebarHidden)
        }
    }

    func testAgentsHasNoSidebarToggleAndDesignsKeepsItsOwn() {
        XCTAssertFalse(WindowSidebarChrome.keepsWorkSplitSidebarToggle(.agents))
        XCTAssertFalse(WindowSidebarChrome.isSidebarToggleEnabled(.agents))
        XCTAssertFalse(WindowSidebarChrome.keepsWorkSplitSidebarToggle(.designs))
        XCTAssertTrue(WindowSidebarChrome.isSidebarToggleEnabled(.designs))
        XCTAssertFalse(WindowSidebarChrome.keepsWorkSplitSidebarToggle(.ideas))
        XCTAssertTrue(WindowSidebarChrome.isSidebarToggleEnabled(.ideas))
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

            model.toggleCurrentSidebar()
            host.layoutSubtreeIfNeeded()

            XCTAssertFalse(
                containsOutlineList(host),
                "sidebar list must leave the tree when the toggle collapses it\n\(dumpTree(host))"
            )
        }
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
