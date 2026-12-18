import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class NavigatorModeRegressionTests: XCTestCase {
    func testHiddenPopoverCannotPresentOrDismissNavigatorSelection() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task()])
        model.selectWorkCard("root")
        XCTAssertTrue(model.isWorkCardPopoverPresented("root"))
        model.setWorkViewMode(.navigator)
        XCTAssertFalse(model.isWorkCardPopoverPresented("root"))
        model.dismissWorkCardPopover()
        XCTAssertEqual(model.selectedWorkCardID, "root")
        XCTAssertEqual(model.navigator.selectedRootID, "root")
        XCTAssertEqual(model.selectionHistory.root(scope: model.navigatorScopeKey), "root")
    }

    func testKanbanScopeRoundTripDoesNotRestoreNavigatorHistory() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task(project: "alpha")])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("root")
        model.toggleProjectFilter("alpha")
        model.setWorkViewMode(.kanban)
        model.clearProjectFilters()
        XCTAssertNil(model.selectedWorkCardID)
        model.toggleProjectFilter("alpha")
        XCTAssertNil(model.selectedWorkCardID)
    }

    func testRevealExpandsNavigatorSectionAndCompletes() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task(section: "landed")])
        model.setWorkViewMode(.navigator)
        let generation = model.navigator.revealGeneration
        var completed = false
        XCTAssertEqual(model.revealWorkCard("root", productID: "product") { _ in completed = true },
                       .revealed(cardID: "root"))
        XCTAssertEqual(model.navigator.mode, .navigator)
        XCTAssertFalse(model.navigatorCollapsed.contains(.landed))
        XCTAssertNotEqual(model.navigator.revealGeneration, generation)
        model.confirmNavigatorReveal(rootID: "root")
        XCTAssertTrue(completed)
    }

    func testRevealsExpandACollapsedSidebar() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task(section: "landed")])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("root")

        model.isWorkSidebarHidden = true
        model.revealNavigatorSelection()
        XCTAssertFalse(model.isWorkSidebarHidden, "the detail pane's Reveal button")
        XCTAssertEqual(model.navigator.pendingRevealScrollID, "root")

        model.isWorkSidebarHidden = true
        model.revealWorkCard("root", productID: "product")
        XCTAssertFalse(model.isWorkSidebarHidden, "a reveal from elsewhere in the app")
    }

    /// The main window mounts the list and the pane in different split-view
    /// columns sharing one focus state. A list that mounts after the reveal
    /// (the sidebar was collapsed) must still pick the reveal up.
    func testListMountedAfterARevealConsumesItBesideTheSeparatePane() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task(section: "landed")])
        model.setWorkViewMode(.navigator)
        model.selectWorkCard("root")
        model.isWorkSidebarHidden = true
        model.revealNavigatorSelection()
        model.presentationUpdates.flush()

        let host = NSHostingView(rootView: SplitNavigatorHost(model: model))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 900, height: 600),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        defer { window.close() }
        let deadline = Date().addingTimeInterval(5)
        while model.navigator.pendingRevealScrollID != nil && Date() < deadline {
            host.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        }
        XCTAssertNil(model.navigator.pendingRevealScrollID)
    }

    func testSidebarListsOnlyALoadedBoard() {
        func presentation(_ main: WorkMainPresentation, loaded: Bool = false) -> NavigatorSidebarPresentation {
            navigatorSidebarPresentation(main: main, isBoardLoaded: { _ in loaded })
        }
        XCTAssertEqual(presentation(.board(productID: "product"), loaded: true), .list)
        XCTAssertEqual(presentation(.board(productID: "product")), .loading)
        XCTAssertEqual(presentation(.loadingProducts(since: nil)), .loading)
        XCTAssertEqual(presentation(.productsFailed(message: "boom")), .empty)
        XCTAssertEqual(presentation(.noProducts), .empty)
        XCTAssertEqual(presentation(.selectProduct), .empty)
    }

    func testSwitcherReachesEveryProductBeyondTheRecentOnes() {
        let model = NavigatorTestFixture.model([])
        let products = (1...9).map {
            WorkProduct(id: "p\($0)", name: "p\($0)", slug: "p\($0)", description: "", repoRemoteURL: nil,
                        status: "active", createdAt: "", updatedAt: "")
        }
        model.products = products
        model.selectWorkProduct("p1")
        XCTAssertFalse(model.moreWorkProducts.isEmpty)
        let choices = WorkSwitcherMenu.choices(for: model)
        for product in products {
            XCTAssertEqual(choices.filter { $0 == .product(product.id) }.count, 1, product.id)
        }
    }

    func testSwitcherOffersTheSidebarsProductAndProjectActions() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task("root", project: "alpha")])
        model.isConnected = true
        model.setWorkViewMode(.navigator)
        model.selectedProjectFilterIDs = ["alpha"]
        let choices = WorkSwitcherMenu.choices(for: model)
        for choice: WorkSwitcherSelection in [.editProduct, .parkProject, .archiveProject, .toggleArchivedProjects] {
            XCTAssertTrue(choices.contains(choice), "\(choice)")
        }
        WorkSwitcherSelection.parkProject.apply(to: model)
        XCTAssertEqual(model.pendingParkRequest?.id, "alpha")
        model.pendingWorkEditRequest = nil
        WorkSwitcherSelection.editProduct.apply(to: model)
        XCTAssertNotNil(model.pendingWorkEditRequest)
    }

    func testAutomationRevealSwitchesToKanban() {
        var task = NavigatorTestFixture.task("automation")
        task.navigator = nil
        task.sourceAutomationId = "automation"
        let model = NavigatorTestFixture.model([task])
        model.setWorkViewMode(.navigator)
        XCTAssertEqual(model.revealWorkCard(task.id, productID: task.productID), .revealed(cardID: task.id))
        XCTAssertEqual(model.navigator.mode, .kanban)
        XCTAssertEqual(model.revealScrollTarget, task.id)
    }

    func testKanbanSwitchPreservesSearchAndNoProjectScopeWhenCardIsVisible() {
        let chore = NavigatorTestFixture.task(kind: "chore")
        let model = NavigatorTestFixture.model([chore])
        model.setWorkViewMode(.navigator)
        model.setFilterToChoresOnly(true)
        model.selectWorkCard("root")
        model.workSearchText = "navigation"
        XCTAssertTrue(model.filterToChoresOnly)
        XCTAssertTrue(model.navigatorScopeKey.contains("unprojected"))
        XCTAssertTrue(model.isTaskVisible(chore))
        XCTAssertEqual(model.navigator.selectedRootID, "root")
        model.setWorkViewMode(.kanban)
        XCTAssertTrue(model.filterToChoresOnly)
        XCTAssertEqual(model.workSearchText, "navigation")
        XCTAssertFalse(model.showBlockedOnly)
        XCTAssertTrue(model.includeChores)
        XCTAssertTrue(model.navigatorScopeKey.contains("unprojected"))
        XCTAssertEqual(model.selectedWorkCardID, "root")
        XCTAssertEqual(model.revealScrollTarget, "root")
        XCTAssertTrue(model.isTaskVisible(chore))
    }

    func testKanbanHandoffClearsFiltersThatHideRoot() {
        for filter in ["blocked", "chores", "search"] {
            let chore = NavigatorTestFixture.task(kind: "chore")
            let revision = NavigatorTestFixture.task("revision", rootID: chore.id)
            let model = NavigatorTestFixture.model([revision])
            model.choresByProductID["product"] = [chore]
            model.setWorkViewMode(.navigator)
            model.selectWorkCard("root")
            switch filter {
            case "blocked": model.showBlockedOnly = true
            case "chores": model.includeChores = false
            default: model.workSearchText = "revision"
            }
            XCTAssertFalse(model.isTaskVisible(chore), filter)
            XCTAssertEqual(model.navigatorSections[1].rows.map(\.id), ["root"], filter)
            model.setWorkViewMode(.kanban)
            XCTAssertFalse(model.showBlockedOnly, filter)
            XCTAssertTrue(model.includeChores, filter)
            XCTAssertEqual(model.workSearchText, "", filter)
            XCTAssertEqual(model.revealScrollTarget, "root", filter)
        }
    }

    func testRevealCompletionRejectsADifferentSelectedRoot() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task(), NavigatorTestFixture.task("other")])
        model.setWorkViewMode(.navigator)
        var completed = false
        model.revealWorkCard("root", productID: "product") { _ in completed = true }
        model.selectWorkCard("other")
        model.confirmNavigatorReveal(rootID: "other")
        XCTAssertFalse(completed)
        model.selectWorkCard("root")
        model.confirmNavigatorReveal(rootID: "root")
        XCTAssertTrue(completed)
        XCTAssertNil(model.navigatorRevealRootID)
    }

    func testSnapshotSynchronizesRestorationAndScopeExclusion() {
        let root = NavigatorTestFixture.task(project: "alpha")
        let model = NavigatorTestFixture.model([root])
        model.setWorkViewMode(.navigator)
        model.selectionHistory.rememberRoot(root.id, scope: model.navigatorScopeKey)
        NavigatorTestFixture.snapshot(model, [root])
        XCTAssertEqual(model.selectedWorkCardID, root.id)
        model.selectedProjectFilterIDs = ["beta"]
        NavigatorTestFixture.snapshot(model, [root])
        XCTAssertNil(model.selectedWorkCardID)
        XCTAssertNil(model.navigator.selectedRootID)
        model.setWorkViewMode(.kanban)
        model.setWorkViewMode(.navigator)
        XCTAssertNil(model.navigator.selectedRootID)
    }

    func testNavigatorCacheInvalidatesForSearchAndSnapshot() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task()])
        XCTAssertEqual(model.navigatorSections[1].rows.count, 1)
        XCTAssertNotNil(model.cachedNavigatorSnapshot)
        XCTAssertNil(model.navigatorCompatibilityMessage)
        XCTAssertNotNil(model.cachedNavigatorCompatibility)
        model.workSearchText = "no match"
        XCTAssertNil(model.cachedNavigatorSnapshot)
        XCTAssertTrue(model.navigatorSections[1].rows.isEmpty)
        model.workSearchText = ""
        NavigatorTestFixture.snapshot(model, [NavigatorTestFixture.task(section: "landed")])
        XCTAssertEqual(model.navigatorSections[5].rows.count, 1)
    }

    func testArchivedProjectFiltersUseTheSharedVisibleScope() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task(project: "alpha")])
        model.selectedProjectFilterIDs = ["alpha"]
        var projects = model.projectsByProductID["product"] ?? []
        projects[0].status = "archived"
        model.projectsByProductID["product"] = projects
        model.showArchivedProjects = false
        XCTAssertTrue(model.visibleSelectedProjectFilterIDs.isEmpty)
        XCTAssertTrue(model.navigatorIncludes(NavigatorTestFixture.task(project: "beta")))
        XCTAssertEqual(model.navigatorScopeKey, "product")
        model.showArchivedProjects = true
        XCTAssertEqual(model.visibleSelectedProjectFilterIDs, ["alpha"])
        XCTAssertFalse(model.navigatorIncludes(NavigatorTestFixture.task(project: "beta")))
    }

    func testToolbarProductSwitchRetargetsTheNavigatorList() {
        let first = NavigatorTestFixture.task("first-root")
        let model = NavigatorTestFixture.model([first])
        model.setWorkViewMode(.navigator)
        let other = WorkProduct(id: "other", name: "other", slug: "other", description: "", repoRemoteURL: nil, status: "active", createdAt: "", updatedAt: "")
        let second = NavigatorTestFixture.task("second-root", productID: other.id)
        model.products = [NavigatorTestFixture.product, other]
        model.applyWorkTree(product: other, projects: [], tasks: [second], chores: [], taskRuntimes: [],
                            dependencies: [], ideas: [], attentionItems: [], attentionGroups: [], attentionMembers: [])
        WorkSwitcherSelection.product(NavigatorTestFixture.product.id).apply(to: model)
        XCTAssertEqual(model.navigatorTasks.map(\.id), ["first-root"])
        let firstScope = model.navigatorScopeKey
        WorkSwitcherSelection.product(other.id).apply(to: model)
        XCTAssertEqual(model.navigatorTasks.map(\.id), ["second-root"])
        XCTAssertNotEqual(model.navigatorScopeKey, firstScope)
        XCTAssertEqual(model.navigatorVisibleRows.map(\.id), ["second-root"])
    }

    func testToolbarNoProjectChoiceScopesTheNavigatorToUnprojectedWork() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task("root", project: "alpha")])
        model.setWorkViewMode(.navigator)
        WorkSwitcherSelection.noProject.apply(to: model)
        XCTAssertTrue(model.filterToChoresOnly)
        XCTAssertTrue(model.navigatorScopeKey.hasSuffix("|unprojected"))
        WorkSwitcherSelection.allProjects.apply(to: model)
        XCTAssertFalse(model.filterToChoresOnly)
    }

    func testProjectInfoSelectionRequestsEditOnlyForExactlyOneSelectedProject() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task("root", project: "alpha")])
        model.setWorkViewMode(.navigator)
        model.pendingWorkEditRequest = nil
        WorkSwitcherSelection.projectInfo.apply(to: model)
        XCTAssertNil(model.pendingWorkEditRequest)
        model.selectedProjectFilterIDs = ["alpha"]
        XCTAssertNotNil(model.selectedProject)
        WorkSwitcherSelection.projectInfo.apply(to: model)
        XCTAssertNotNil(model.pendingWorkEditRequest)
        model.pendingWorkEditRequest = nil
        model.selectedProjectFilterIDs = ["alpha", "beta"]
        WorkSwitcherSelection.projectInfo.apply(to: model)
        XCTAssertNil(model.pendingWorkEditRequest)
    }

    func testProjectNotificationsSelectionInvokesTheOpenerOnly() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task("root")])
        var opened = 0
        WorkSwitcherSelection.projectNotifications.apply(to: model) { opened += 1 }
        XCTAssertEqual(opened, 1)
        WorkSwitcherSelection.allProjects.apply(to: model) { opened += 1 }
        XCTAssertEqual(opened, 1)
    }

    func testSwitcherChoicesIncludeNoProjectAfterAllProjectsAndGateProjectRows() {
        let model = NavigatorTestFixture.model([NavigatorTestFixture.task("root", project: "alpha")])
        model.setWorkViewMode(.navigator)
        let choices = WorkSwitcherMenu.choices(for: model)
        let all = choices.firstIndex(of: .allProjects)
        XCTAssertNotNil(all)
        XCTAssertEqual(choices.firstIndex(of: .noProject), all.map { $0 + 1 })
        XCTAssertFalse(choices.contains(.projectNotifications) && model.navigatorProjectAttentionCount == 0)
        XCTAssertEqual(choices.contains(.projectInfo), WorkSwitcherMenu.showsProjectInfo(model))
    }

    func testRootHistoryPrunesDeletedScopesAndSkipsUnchangedWrites() {
        let model = NavigatorTestFixture.model([])
        model.selectionHistory.rememberRoot("root", scope: "product|alpha")
        let saved = model.defaults.data(forKey: WorkSelectionHistory.storageKey)
        model.selectionHistory.rememberRoot("root", scope: "product|alpha")
        XCTAssertEqual(saved, model.defaults.data(forKey: WorkSelectionHistory.storageKey))
        model.selectionHistory.pruneProjects(productID: "product", validIDs: ["beta"])
        XCTAssertNil(model.selectionHistory.root(scope: "product|alpha"))
        model.selectionHistory.rememberRoot("root", scope: "product")
        model.selectionHistory.pruneProducts(validIDs: [])
        XCTAssertNil(model.selectionHistory.root(scope: "product"))
    }
}

private struct SplitNavigatorHost: View {
    let model: ChatViewModel
    @FocusState private var focus: NavigatorFocus?

    var body: some View {
        HStack(spacing: 0) {
            WorkNavigatorList(model: model, focus: $focus).frame(width: 280)
            WorkNavigatorPane(model: model, focus: $focus)
        }
    }
}
