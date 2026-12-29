import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class WorkSwitcherTests: XCTestCase {
    private func withDefaults(_ body: @MainActor (UserDefaults) throws -> Void) rethrows {
        let name = "work-switcher-tests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        defer { defaults.removePersistentDomain(forName: name) }
        try body(defaults)
    }

    private func model(_ defaults: UserDefaults) -> ChatViewModel {
        ChatViewModel(socketPath: "/tmp/boss-test-\(UUID().uuidString).sock", defaults: defaults)
    }

    private func product(_ id: String) -> WorkProduct {
        WorkProduct(id: id, name: id, slug: id, description: "", repoRemoteURL: nil,
                    status: "active", createdAt: "", updatedAt: "")
    }

    private func project(_ id: String, product: String = "Alpha") -> WorkProject {
        WorkProject(id: id, productID: product, name: id, slug: id, description: "", goal: "",
                    status: "active", priority: "medium", createdAt: "", updatedAt: "")
    }

    func testRecentOrderingFallbackLimitAndActiveItem() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = (0..<10).reversed().map { product("Product \($0)") }
            XCTAssertEqual(model.recentWorkProducts.map(\.id), (0..<7).map { "Product \($0)" })
            model.selectWorkProduct("Product 8")
            model.selectWorkProduct("Product 7")
            model.selectWorkProduct("Product 8")
            XCTAssertEqual(Array(model.recentWorkProducts.prefix(2).map(\.id)), ["Product 8", "Product 7"])
            XCTAssertEqual(model.recentWorkProducts.count, 7)

            var history = WorkSelectionHistory(defaults: defaults)
            for index in 0..<10 { history.useProduct("Product \(index)") }
            let recent = history.products(fallback: model.products.map(\.id), selected: "Product 0")
            XCTAssertEqual(recent.count, 7)
            XCTAssertTrue(recent.contains("Product 0"))
            XCTAssertEqual(recent.first, "Product 9")
        }
    }

    func testHistoryAndSidebarVisibilitySurviveNewModelAndDefaultsInstances() {
        let name = "work-switcher-relaunch.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        defer { defaults.removePersistentDomain(forName: name) }
        let first = model(defaults)
        first.products = [product("Alpha"), product("Beta")]
        first.projectsByProductID["Alpha"] = [project("One"), project("Two")]
        first.selectWorkProduct("Beta")
        first.selectWorkProduct("Alpha")
        first.toggleProjectFilter("Two")
        first.toggleProjectFilter("One")
        first.isWorkSidebarHidden = true

        let relaunched = model(UserDefaults(suiteName: name)!)
        // Histories must survive the period before work trees arrive.
        relaunched.products = first.products
        relaunched.projectsByProductID = first.projectsByProductID
        XCTAssertEqual(relaunched.recentWorkProducts.map(\.id), ["Alpha", "Beta"])
        XCTAssertEqual(relaunched.recentWorkProjects.map(\.id), ["One", "Two"])
        XCTAssertEqual(relaunched.selectedProjectFilterIDs, ["One", "Two"])
        XCTAssertTrue(relaunched.isWorkSidebarHidden)
        relaunched.isWorkSidebarHidden = false
        XCTAssertFalse(model(UserDefaults(suiteName: name)!).isWorkSidebarHidden)
    }

    func testDeletedAndArchivedItemsArePrunedDurably() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha"), product("Beta"), product("Gamma")]
            model.selectWorkProduct("Beta")
            model.selectWorkProduct("Gamma")
            model.selectWorkProduct("Alpha")
            model.projectsByProductID["Alpha"] = [project("One"), project("Two"), project("Three")]
            model.toggleProjectFilter("Two")
            model.toggleProjectFilter("Three")
            model.products.removeAll { $0.id == "Beta" }
            model.products[1].status = "archived"
            model.applyEventForTest(.productsList(products: model.products))
            model.projectsByProductID["Alpha"]?.removeAll { $0.id == "Two" }
            model.projectsByProductID["Alpha"]?[1].status = "archived"
            model.applyEventForTest(.projectsList(productId: "Alpha", projects: model.projectsByProductID["Alpha"]!))
            XCTAssertEqual(model.recentWorkProducts.map(\.id), ["Alpha"])
            XCTAssertEqual(model.recentWorkProjects.map(\.id), ["One"])
            // Reintroduced IDs must use fallback order, not their deleted history.
            let restored = WorkSelectionHistory(defaults: defaults)
            XCTAssertEqual(restored.products(fallback: ["Alpha", "Beta", "Gamma"], selected: nil), ["Alpha", "Beta", "Gamma"])
            XCTAssertEqual(restored.projects(productID: "Alpha", fallback: ["One", "Three", "Two"], selected: []), ["One", "Three", "Two"])
        }
    }

    func testSidebarAndDropdownShareSelectionCommandsInBothDirections() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha"), product("Beta")]
            model.projectsByProductID["Alpha"] = [project("One"), project("Two")]
            model.projectsByProductID["Beta"] = [project("Other", product: "Beta")]
            model.selectWorkProduct("Alpha") // Sidebar selection.
            model.toggleProjectFilter("Two")
            XCTAssertEqual(model.workSwitcherLabel, "Alpha · Two")
            XCTAssertEqual(model.recentWorkProjects.first?.id, "Two")
            WorkSwitcherSelection.project("One").apply(to: model)
            XCTAssertEqual(model.selectedProjectFilterIDs, ["One", "Two"])
            XCTAssertEqual(model.workSwitcherLabel, "Alpha · 2 projects")
            WorkSwitcherSelection.allProjects.apply(to: model)
            XCTAssertFalse(model.hasProjectFilters)
            WorkSwitcherSelection.product("Beta").apply(to: model)
            XCTAssertEqual(model.selectedWorkProductID, "Beta")
            XCTAssertEqual(model.recentWorkProjects.map(\.id), ["Other"])
            // Card reveal and other direct changes also feed history.
            model.selectedWorkProductID = "Alpha"
            model.selectedProjectFilterIDs = ["Two"]
            XCTAssertEqual(model.recentWorkProducts.first?.id, "Alpha")
            XCTAssertEqual(model.recentWorkProjects.first?.id, "Two")
        }
    }

    func testPartialUpdatesDoNotEraseUnloadedHistory() {
        withDefaults { defaults in
            var history = WorkSelectionHistory(defaults: defaults)
            history.useProduct("Gamma")
            history.useProduct("Beta")
            history.useProjects(["Two"], productID: "Beta")
            history.useProjects(["Three"], productID: "Beta")
            let model = model(defaults)
            model.upsertProduct(product("Alpha"))
            model.upsertProject(project("One", product: "Beta"))
            let restored = WorkSelectionHistory(defaults: defaults)
            XCTAssertEqual(restored.products(fallback: ["Alpha", "Beta", "Gamma"], selected: nil), ["Beta", "Gamma", "Alpha"])
            XCTAssertEqual(restored.projects(productID: "Beta", fallback: ["One", "Two", "Three"], selected: []), ["Three", "Two", "One"])
            var archived = product("Beta")
            archived.status = "archived"
            model.upsertProduct(archived)
            let pruned = WorkSelectionHistory(defaults: defaults)
            XCTAssertEqual(pruned.products(fallback: ["Alpha", "Beta", "Gamma"], selected: nil), ["Gamma", "Alpha", "Beta"])
            XCTAssertEqual(pruned.projects(productID: "Beta", fallback: ["One", "Two", "Three"], selected: []), ["One", "Two", "Three"])
        }
    }

    func testSwitcherVisibilityFollowsSidebarAndWorkMode() {
        withDefaults { defaults in
            let model = model(defaults)
            model.navigationMode = .work
            model.isWorkSidebarHidden = false
            XCTAssertFalse(WorkSwitcherToolbar.isVisible(model: model))
            model.isWorkSidebarHidden = true
            XCTAssertTrue(WorkSwitcherToolbar.isVisible(model: model))
            model.navigationMode = .designs
            XCTAssertFalse(WorkSwitcherToolbar.isVisible(model: model))
            model.navigationMode = .work
            XCTAssertTrue(WorkSwitcherToolbar.isVisible(model: model))
            // Work with the sidebar showing uses the sidebar switcher, in both
            // Navigator and Kanban. The toolbar copy returns when the sidebar hides.
            model.isWorkSidebarHidden = false
            model.setWorkViewMode(.navigator)
            XCTAssertFalse(WorkSwitcherToolbar.isVisible(model: model))
            model.setWorkViewMode(.kanban)
            XCTAssertFalse(WorkSwitcherToolbar.isVisible(model: model))
            model.isWorkSidebarHidden = true
            XCTAssertTrue(WorkSwitcherToolbar.isVisible(model: model))
        }
    }

    func testProductsOnlyMenuOmitsProjectsAndKeepsProductActions() {
        withDefaults { defaults in
            let model = model(defaults)
            model.isConnected = true
            model.products = [product("Alpha"), product("Beta")]
            model.projectsByProductID["Alpha"] = [project("One"), project("Two")]
            model.selectWorkProduct("Alpha")
            model.toggleProjectFilter("One")
            let full = WorkSwitcherMenu.choices(for: model)
            let productsOnly = WorkSwitcherMenu.choices(for: model, productsOnly: true)
            XCTAssertTrue(full.contains(.allProjects))
            XCTAssertTrue(full.contains(.project("One")))
            XCTAssertTrue(full.contains(.toggleParked))
            XCTAssertEqual(productsOnly.filter { $0 == .product("Alpha") }.count, 1)
            XCTAssertEqual(productsOnly.filter { $0 == .product("Beta") }.count, 1)
            XCTAssertTrue(productsOnly.contains(.editProduct))
            XCTAssertFalse(productsOnly.contains(.allProjects))
            XCTAssertFalse(productsOnly.contains(.noProject))
            XCTAssertFalse(productsOnly.contains(.project("One")))
            XCTAssertFalse(productsOnly.contains(.project("Two")))
            XCTAssertFalse(productsOnly.contains(.toggleParked))
            XCTAssertFalse(productsOnly.contains(.toggleArchivedProjects))
            XCTAssertEqual(model.workProductSwitcherLabel, "Alpha")
            XCTAssertEqual(model.workSwitcherLabel, "Alpha · One")
        }
    }

    func testManySelectedProjectsAreAllListedAndMenuHeightIsBounded() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha")]
            model.selectWorkProduct("Alpha")
            let ids = (0..<12).map { "Project \($0)" }
            model.projectsByProductID["Alpha"] = ids.map { project($0) }
            for id in ids { model.toggleProjectFilter(id) }
            XCTAssertEqual(model.recentWorkProjects.count, 12)
            let host = NSHostingView(rootView: WorkSwitcherMenu(model: model) {})
            host.frame = NSRect(x: 0, y: 0, width: 320, height: 2000)
            host.layoutSubtreeIfNeeded()
            XCTAssertLessThanOrEqual(host.fittingSize.height, WorkSwitcherMenu.maxMenuHeight + 16 + 1)
        }
    }

    func testSwitcherReachesAllProjectsArchivedAndParkedToggle() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha")]
            model.selectWorkProduct("Alpha")
            var projects = (0..<10).map { project("P\($0)") }
            var archived = project("Old")
            archived.status = "archived"
            projects.append(archived)
            model.projectsByProductID["Alpha"] = projects
            XCTAssertEqual(model.recentWorkProjects.count, 7)
            XCTAssertEqual(model.moreWorkProjects.count, 3)
            XCTAssertFalse(model.moreWorkProjects.contains { $0.id == "Old" })
            model.setShowArchivedProjects(true)
            XCTAssertEqual(model.moreWorkProjects.count, 4)
            XCTAssertTrue(model.moreWorkProjects.contains { $0.id == "Old" })
            XCTAssertFalse(model.showParked)
            WorkSwitcherSelection.toggleParked.apply(to: model)
            XCTAssertTrue(model.showParked)
            WorkSwitcherSelection.toggleParked.apply(to: model)
            XCTAssertFalse(model.showParked)
        }
    }

    func testArrowKeysAndReturnSelectFromRealMenu() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha"), product("Beta")]
            model.selectWorkProduct("Alpha")
            var dismissed = false
            var requests: [[String: Any]] = []
            model.engine.outboundRecorder = { requests.append($0) }
            let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 320, height: 300),
                                  styleMask: [.titled], backing: .buffered, defer: false)
            window.isReleasedWhenClosed = false
            let host = NSHostingView(rootView: WorkSwitcherMenu(model: model) { dismissed = true })
            window.contentView = host
            defer {
                window.contentView = nil
                window.close()
            }
            for _ in 0..<5 {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }
            @MainActor func focusable(_ view: NSView) -> NSView? {
                for child in view.subviews {
                    if let found = focusable(child) { return found }
                }
                return view.acceptsFirstResponder ? view : nil
            }
            let target = focusable(host)
            XCTAssertNotNil(target)
            XCTAssertTrue(window.firstResponder === target, "Opening the popup must install keyboard focus")
            XCTAssertTrue(requests.isEmpty, "Opening the menu must only read local state")
            @MainActor func key(_ characters: String, code: UInt16) {
                let event = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [],
                    timestamp: 0, windowNumber: window.windowNumber, context: nil,
                    characters: characters, charactersIgnoringModifiers: characters,
                    isARepeat: false, keyCode: code)!
                window.firstResponder?.keyDown(with: event)
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }
            key("\u{F701}", code: 125)
            key("\u{F700}", code: 126)
            key("\u{F701}", code: 125)
            key("\r", code: 36)
            XCTAssertEqual(model.selectedWorkProductID, "Beta")
            XCTAssertTrue(dismissed)
        }
    }

    func testSelectProductInstructionFollowsPlacement() {
        XCTAssertEqual(
            WorkSwitcherToolbar.selectProductInstruction(placement: .sidebar),
            "Choose a product from the switcher in the sidebar."
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.selectProductInstruction(placement: .toolbar),
            "Choose a product from the switcher in the toolbar."
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.selectProductInstruction(placement: .sidebarToolbar),
            "Choose a product from the switcher above the sidebar."
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.selectProductInstruction(placement: nil),
            "Choose a product from the switcher in the sidebar."
        )
    }

    func testResolvedPlacementKeepsSidebarUntilTitlebarMounts() {
        XCTAssertEqual(
            WorkSwitcherToolbar.resolvedPlacement(planned: .sidebarToolbar, titlebarMounted: false),
            .sidebar
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.resolvedPlacement(planned: .sidebarToolbar, titlebarMounted: true),
            .sidebarToolbar
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.resolvedPlacement(planned: .sidebar, titlebarMounted: false),
            .sidebar
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.resolvedPlacement(planned: .toolbar, titlebarMounted: false),
            .toolbar
        )
        XCTAssertNil(WorkSwitcherToolbar.resolvedPlacement(planned: nil, titlebarMounted: false))
    }

    func testNavigatorSidebarShowsSwitcherWhenUnselectedLoadingAndIncompatible() {
        withDefaults { defaults in
            // 1. No active products -> no switcher header.
            let emptyModel = model(defaults)
            emptyModel.setWorkViewMode(.navigator)
            emptyModel.presentationUpdates.flush()
            XCTAssertFalse(NavigatorSidebarValue(model: emptyModel).hasActiveProducts)
            XCTAssertNil(findSwitcherAccessibilityFrame(in: NavigatorSidebarTestHost(model: emptyModel)))

            // 2. Active products, no selection (.selectProduct -> .empty).
            let unselectedModel = model(defaults)
            unselectedModel.products = [product("Alpha"), product("Beta")]
            unselectedModel.setWorkViewMode(.navigator)
            unselectedModel.presentationUpdates.flush()
            let unselectedValue = NavigatorSidebarValue(model: unselectedModel)
            XCTAssertTrue(unselectedValue.hasActiveProducts)
            XCTAssertEqual(unselectedValue.presentation, .empty)
            XCTAssertNotNil(
                findSwitcherAccessibilityFrame(in: NavigatorSidebarTestHost(model: unselectedModel)),
                "Navigator sidebar must mount the product switcher when no product is selected"
            )

            // 3. Selected product whose board has not loaded (.board -> .loading).
            let loadingModel = model(defaults)
            loadingModel.products = [product("Alpha"), product("Beta")]
            loadingModel.selectWorkProduct("Alpha")
            loadingModel.setWorkViewMode(.navigator)
            loadingModel.presentationUpdates.flush()
            let loadingValue = NavigatorSidebarValue(model: loadingModel)
            XCTAssertTrue(loadingValue.hasActiveProducts)
            XCTAssertEqual(loadingValue.presentation, .loading)
            XCTAssertNotNil(
                findSwitcherAccessibilityFrame(in: NavigatorSidebarTestHost(model: loadingModel)),
                "Navigator sidebar must mount the product switcher while the board is loading"
            )

            // 4. Loaded board with an incompatible projection (compatibilityMessage != nil).
            let incompatibleModel = model(defaults)
            let alpha = product("Alpha")
            let legacyTask = WorkTask(
                id: "legacy", productID: alpha.id, projectID: nil, kind: "task",
                name: "Legacy task", description: "", status: "todo", priority: "medium",
                ordinal: 0, prURL: nil, deletedAt: nil, createdAt: "", updatedAt: ""
            )
            incompatibleModel.products = [alpha, product("Beta")]
            incompatibleModel.selectWorkProduct(alpha.id)
            incompatibleModel.applyEventForTest(.workTree(
                product: alpha, projects: [], tasks: [legacyTask], chores: [],
                taskRuntimes: [], dependencies: [], ideas: []
            ))
            incompatibleModel.setWorkViewMode(.navigator)
            incompatibleModel.presentationUpdates.flush()
            let incompatibleValue = NavigatorSidebarValue(model: incompatibleModel)
            XCTAssertTrue(incompatibleValue.hasActiveProducts)
            XCTAssertEqual(incompatibleValue.presentation, .list)
            XCTAssertNotNil(incompatibleModel.navigatorCompatibilityMessage)
            XCTAssertNotNil(
                findSwitcherAccessibilityFrame(in: NavigatorSidebarTestHost(model: incompatibleModel)),
                "Navigator sidebar must keep the product switcher mounted when the projection is incompatible"
            )
        }
    }

    func testNavigatorAndKanbanSidebarSwitchersAlignVertically() throws {
        try withDefaults { defaults in
            let alpha = product("Alpha")
            let task = WorkTask(
                id: "t1", productID: alpha.id, projectID: nil, kind: "task",
                name: "Task", description: "", status: "todo", priority: "medium",
                ordinal: 0, prURL: nil, deletedAt: nil, createdAt: "", updatedAt: ""
            )
            let navModel = model(defaults)
            navModel.products = [alpha]
            navModel.selectWorkProduct(alpha.id)
            navModel.applyEventForTest(.workTree(
                product: alpha, projects: [], tasks: [task], chores: [],
                taskRuntimes: [], dependencies: [], ideas: []
            ))
            navModel.setWorkViewMode(.navigator)
            navModel.presentationUpdates.flush()

            let kanbanModel = model(defaults)
            kanbanModel.products = [alpha]
            kanbanModel.selectWorkProduct(alpha.id)
            kanbanModel.setWorkViewMode(.kanban)
            kanbanModel.presentationUpdates.flush()

            let navTopInset = try XCTUnwrap(findSwitcherTopInset(in: NavigatorSidebarTestHost(model: navModel)))
            let kanbanTopInset = try XCTUnwrap(findSwitcherTopInset(in: WorkSidebarView(model: kanbanModel)))
            XCTAssertEqual(
                navTopInset, kanbanTopInset, accuracy: 1.0,
                "Navigator and Kanban sidebar switchers must sit at the same top inset"
            )
        }
    }

    func testDisabledSidebarSwitcherIgnoresCmdShiftP() {
        withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha"), product("Beta")]
            model.selectWorkProduct("Alpha")
            model.presentationUpdates.flush()

            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 280, height: 400),
                styleMask: [.titled], backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            let host = NSHostingView(
                rootView: WorkSwitcherSidebarHeader(model: model, productsOnly: false)
                    .disabled(true)
                    .accessibilityHidden(true)
            )
            window.contentView = host
            defer { window.close() }
            for _ in 0..<5 {
                host.layoutSubtreeIfNeeded()
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }

            let event = NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [.command, .shift],
                timestamp: 0, windowNumber: window.windowNumber, context: nil,
                characters: "P", charactersIgnoringModifiers: "p",
                isARepeat: false, keyCode: 35
            )!
            XCTAssertFalse(
                window.performKeyEquivalent(with: event),
                "Cmd-Shift-P must not trigger a disabled sidebar switcher"
            )
            XCTAssertTrue(
                window.childWindows?.isEmpty ?? true,
                "Disabled sidebar switcher must not present a popover"
            )
        }
    }

    func testPlacementMatrixMovesSwitcherOnlyInFullScreenWithVisibleSidebar() {
        // Non-Work tabs never show the Work switcher.
        for mode in NavigationMode.allCases where mode != .work {
            for hidden in [false, true] {
                for fullScreen in [false, true] {
                    XCTAssertNil(
                        WorkSwitcherToolbar.placement(
                            navigationMode: mode,
                            isWorkSidebarHidden: hidden,
                            isWindowFullScreen: fullScreen
                        )
                    )
                }
            }
        }
        // Work with sidebar visible: windowed/zoomed -> sidebar, full screen -> sidebarToolbar.
        XCTAssertEqual(
            WorkSwitcherToolbar.placement(navigationMode: .work, isWorkSidebarHidden: false, isWindowFullScreen: false),
            .sidebar
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.placement(navigationMode: .work, isWorkSidebarHidden: false, isWindowFullScreen: true),
            .sidebarToolbar
        )
        // Work with sidebar hidden: always toolbar, whether windowed or full screen.
        XCTAssertEqual(
            WorkSwitcherToolbar.placement(navigationMode: .work, isWorkSidebarHidden: true, isWindowFullScreen: false),
            .toolbar
        )
        XCTAssertEqual(
            WorkSwitcherToolbar.placement(navigationMode: .work, isWorkSidebarHidden: true, isWindowFullScreen: true),
            .toolbar
        )
    }

    func testFullScreenObserverTracksNotificationsAndIgnoresZoomedWindow() {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 480),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        defer { window.close() }

        let observer = WindowFullScreenObserver()
        observer.attach(to: window)
        defer { observer.detach() }
        RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        XCTAssertFalse(observer.isFullScreen)

        window.setFrame(NSRect(x: 0, y: 0, width: 1800, height: 1100), display: false)
        XCTAssertFalse(
            window.styleMask.contains(.fullScreen),
            "A zoomed-size frame must not set the native full-screen style mask"
        )
        XCTAssertFalse(observer.isFullScreen, "Zoomed windows keep the picker in the sidebar")

        NotificationCenter.default.post(name: NSWindow.didEnterFullScreenNotification, object: window)
        XCTAssertTrue(observer.isFullScreen)

        NotificationCenter.default.post(name: NSWindow.willExitFullScreenNotification, object: window)
        XCTAssertFalse(observer.isFullScreen, "Must return to the sidebar before traffic lights animate back in")

        NotificationCenter.default.post(name: NSWindow.didEnterFullScreenNotification, object: window)
        XCTAssertTrue(observer.isFullScreen)

        NotificationCenter.default.post(name: NSWindow.didExitFullScreenNotification, object: window)
        XCTAssertFalse(observer.isFullScreen)

        let fullScreenWindow = FullScreenStyleMaskWindow(
            contentRect: NSRect(x: 0, y: 0, width: 640, height: 480),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        fullScreenWindow.isReleasedWhenClosed = false
        defer { fullScreenWindow.close() }
        XCTAssertTrue(fullScreenWindow.styleMask.contains(.fullScreen))
        let fullScreenObserver = WindowFullScreenObserver()
        fullScreenObserver.attach(to: fullScreenWindow)
        defer { fullScreenObserver.detach() }
        var drainedMainQueueTurn = false
        DispatchQueue.main.async { drainedMainQueueTurn = true }
        let drainDeadline = Date().addingTimeInterval(2.0)
        while !drainedMainQueueTurn, Date() < drainDeadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        XCTAssertTrue(drainedMainQueueTurn, "Main queue turn must drain promptly")
        XCTAssertTrue(
            fullScreenObserver.isFullScreen,
            "Attaching to a window whose style mask already contains .fullScreen must publish after the next runloop turn"
        )
    }

    func testSidebarsOmitSwitcherRowWhenMovedToTitlebarStrip() {
        runSidebarsOmitSwitcherRowCheck(phaseLog: SidebarSwitcherPhaseLog())
    }

    func testSidebarsOmitSwitcherRowEmitsPhaseMarkersInExecutionOrder() throws {
        var writes: [String] = []
        let log = SidebarSwitcherPhaseLog { data in
            writes.append(String(decoding: data, as: UTF8.self))
        }
        runSidebarsOmitSwitcherRowCheck(phaseLog: log)

        XCTAssertFalse(writes.isEmpty)
        var phases: [String] = []
        var previousElapsedMs: Int64 = 0
        for chunk in writes {
            XCTAssertTrue(chunk.hasSuffix("\n"), "Each phase write must flush a complete line: \(chunk)")
            let trimmed = chunk.dropLast()
            XCTAssertFalse(trimmed.contains("\n"), "Each write must carry one phase marker: \(chunk)")
            XCTAssertTrue(trimmed.hasPrefix("\(SidebarSwitcherPhaseLog.markerPrefix) phase="), String(trimmed))
            let fields = Dictionary(
                uniqueKeysWithValues: trimmed
                    .split(separator: " ")
                    .dropFirst()
                    .compactMap { token -> (String, String)? in
                        guard let eq = token.firstIndex(of: "=") else { return nil }
                        return (String(token[..<eq]), String(token[token.index(after: eq)...]))
                    }
            )
            let phase = try XCTUnwrap(fields["phase"])
            let elapsedMs = try XCTUnwrap(fields["elapsed_ms"].flatMap { Int64($0) })
            XCTAssertNotNil(fields["windows"].flatMap { Int($0) })
            XCTAssertGreaterThanOrEqual(elapsedMs, previousElapsedMs)
            previousElapsedMs = elapsedMs
            phases.append(phase)
        }

        XCTAssertEqual(phases.first, "setup-defaults")
        XCTAssertEqual(phases.last, "complete")
        let kanbanSwitchIndex = try XCTUnwrap(phases.firstIndex(of: "switch-to-kanban"))
        let teardownDefaultsIndex = try XCTUnwrap(phases.firstIndex(of: "teardown-defaults"))
        XCTAssertLessThan(kanbanSwitchIndex, teardownDefaultsIndex)

        for surface in ["navigator-shown", "navigator-omitted", "kanban-shown", "kanban-omitted"] {
            let enableIdx = try XCTUnwrap(phases.firstIndex(of: "\(surface):ax-enable"))
            let mountIdx = try XCTUnwrap(phases.firstIndex(of: "\(surface):mount-window"))
            let layoutIdx = try XCTUnwrap(phases.firstIndex(of: "\(surface):layout-runloop"))
            let queryIdx = try XCTUnwrap(phases.firstIndex(of: "\(surface):ax-query"))
            let teardownIdx = try XCTUnwrap(phases.firstIndex(of: "\(surface):teardown-window"))
            XCTAssertLessThan(enableIdx, mountIdx, surface)
            XCTAssertLessThan(mountIdx, layoutIdx, surface)
            XCTAssertLessThan(layoutIdx, queryIdx, surface)
            XCTAssertLessThan(queryIdx, teardownIdx, surface)
            if surface.hasPrefix("navigator-") {
                XCTAssertLessThan(teardownIdx, kanbanSwitchIndex, surface)
            } else {
                XCTAssertGreaterThan(enableIdx, kanbanSwitchIndex, surface)
                XCTAssertLessThan(teardownIdx, teardownDefaultsIndex, surface)
            }
        }
    }

    func testSidebarsOmitSwitcherRowCompletesWithLiveTitlebarHostAndPendingUpdates() {
        withDefaults { backgroundDefaults in
            let alpha = product("Alpha")
            let backgroundModel = model(backgroundDefaults)
            backgroundModel.products = [alpha]
            backgroundModel.selectWorkProduct(alpha.id)
            backgroundModel.presentationUpdates.flush()

            // Leave an active titlebar host (30 Hz chromeTimer on RunLoop.main)
            // and pre-enabled AXEnhancedUserInterface live across the check.
            let fixture = TitlebarHostFixture(sidebarWidth: 280)
            defer { fixture.close() }
            let titlebarHost = WorkSwitcherTitlebarHost()
            defer { titlebarHost.detach() }
            XCTAssertTrue(
                titlebarHost.update(
                    window: fixture.window,
                    content: AnyView(WorkSwitcherSidebarToolbarContent(model: backgroundModel)),
                    isPresented: true
                )
            )

            var recordedPhases: [String] = []
            let log = SidebarSwitcherPhaseLog { data in
                let text = String(decoding: data, as: UTF8.self)
                if let range = text.range(of: "phase=") {
                    let tail = text[range.upperBound...]
                    let phase = tail.prefix { $0 != " " && $0 != "\n" }
                    recordedPhases.append(String(phase))
                }
            }

            AccessibilityTestHelpers.withAccessibilityTree {
                runSidebarsOmitSwitcherRowCheck(
                    phaseLog: log,
                    flushBeforeHosting: false
                ) { model, selectedProduct in
                    let proj = self.project("One", product: selectedProduct.id)
                    let task = WorkTask(
                        id: "t_live", productID: selectedProduct.id, projectID: proj.id,
                        kind: "task", name: "Task", description: "", status: "todo",
                        priority: "medium", ordinal: 0, prURL: nil, deletedAt: nil,
                        createdAt: "", updatedAt: ""
                    )
                    model.projectsByProductID[selectedProduct.id] = [proj]
                    model.applyEventForTest(.workTree(
                        product: selectedProduct, projects: [proj], tasks: [task],
                        chores: [], taskRuntimes: [], dependencies: [], ideas: []
                    ))
                }
            }

            XCTAssertEqual(recordedPhases.last, "complete")
        }
    }

    private func runSidebarsOmitSwitcherRowCheck(
        phaseLog: SidebarSwitcherPhaseLog,
        flushBeforeHosting: Bool = true,
        configureModel: @MainActor (ChatViewModel, WorkProduct) -> Void = { _, _ in }
    ) {
        phaseLog.mark("setup-defaults")
        let suiteName = "work-switcher-tests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        do {
            defer {
                phaseLog.mark("teardown-defaults")
                defaults.removePersistentDomain(forName: suiteName)
            }
            phaseLog.mark("setup-model")
            let alpha = product("Alpha")
            let model = model(defaults)
            model.products = [alpha]
            model.selectWorkProduct(alpha.id)
            configureModel(model, alpha)
            model.setWorkViewMode(.navigator)
            if flushBeforeHosting {
                model.presentationUpdates.flush()
            }

            XCTAssertNotNil(
                findSwitcherAccessibilityFrame(
                    in: NavigatorSidebarTestHost(model: model, showsSwitcherInSidebar: true),
                    phasePrefix: "navigator-shown",
                    phaseLog: phaseLog
                )
            )
            XCTAssertNil(
                findSwitcherAccessibilityFrame(
                    in: NavigatorSidebarTestHost(model: model, showsSwitcherInSidebar: false),
                    phasePrefix: "navigator-omitted",
                    phaseLog: phaseLog
                ),
                "Navigator sidebar must omit its switcher row when the picker moves into the titlebar strip"
            )

            phaseLog.mark("switch-to-kanban")
            model.setWorkViewMode(.kanban)
            if flushBeforeHosting {
                model.presentationUpdates.flush()
            }
            XCTAssertNotNil(
                findSwitcherAccessibilityFrame(
                    in: WorkSidebarView(model: model, showsSwitcherInSidebar: true),
                    phasePrefix: "kanban-shown",
                    phaseLog: phaseLog
                )
            )
            XCTAssertNil(
                findSwitcherAccessibilityFrame(
                    in: WorkSidebarView(model: model, showsSwitcherInSidebar: false),
                    phasePrefix: "kanban-omitted",
                    phaseLog: phaseLog
                ),
                "Kanban sidebar must omit its switcher row when the picker moves into the titlebar strip"
            )
        }
        phaseLog.mark("complete")
    }

    func testTitlebarHostInstallsAlignedToSidebarAndClearsWhenHidden() throws {
        try withDefaults { defaults in
            let alpha = product("Alpha")
            let model = model(defaults)
            model.products = [alpha]
            model.selectWorkProduct(alpha.id)
            model.presentationUpdates.flush()

            let fixture = TitlebarHostFixture(sidebarWidth: 280)
            defer { fixture.close() }

            let host = WorkSwitcherTitlebarHost()
            defer { host.detach() }
            XCTAssertTrue(
                host.update(
                    window: fixture.window,
                    content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                    isPresented: true
                )
            )
            let container = try XCTUnwrap(host.installedContainerView)
            XCTAssertFalse(container.isHidden)
            XCTAssertEqual(container.frame.minX, 0, accuracy: 1.0)
            XCTAssertEqual(container.frame.width, 280, accuracy: 2.0)

            AccessibilityTestHelpers.withAccessibilityTree {
                pump(container.hosting)
                XCTAssertNotNil(
                    AccessibilityTestHelpers.findIdentifier("work.recentSwitcher", in: container),
                    "Presented titlebar host must expose the switcher"
                )
            }

            // Resizing the sidebar updates the titlebar picker's width.
            fixture.split.setPosition(320, ofDividerAt: 0)
            fixture.split.layoutSubtreeIfNeeded()
            NotificationCenter.default.post(name: NSSplitView.didResizeSubviewsNotification, object: fixture.split)
            XCTAssertEqual(container.frame.width, 320, accuracy: 2.0)

            // Hiding the titlebar host hides the container and clears the switcher.
            XCTAssertFalse(
                host.update(
                    window: fixture.window,
                    content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                    isPresented: false
                )
            )
            XCTAssertTrue(container.isHidden)
            AccessibilityTestHelpers.withAccessibilityTree {
                XCTAssertNil(
                    AccessibilityTestHelpers.findIdentifier("work.recentSwitcher", in: container),
                    "Hidden titlebar host must not leave a duplicate switcher in the accessibility tree"
                )
            }
        }
    }

    func testTitlebarHostClampsToggleInsideStripAndFallsBackWhenTooNarrow() throws {
        try withDefaults { defaults in
            let model = model(defaults)
            model.products = [product("Alpha")]
            model.selectWorkProduct("Alpha")
            model.presentationUpdates.flush()

            let fixture = TitlebarHostFixture(sidebarWidth: 280)
            defer { fixture.close() }
            let hosting = NSHostingView(rootView: AnyView(EmptyView()))

            fixture.placeToggle(atX: 400, width: 32)
            let beyond = try XCTUnwrap(
                WorkSwitcherTitlebarHost.computeFrame(
                    in: fixture.titlebarView(),
                    window: fixture.window,
                    hosting: hosting
                )
            )
            XCTAssertEqual(beyond.width, 280, accuracy: 2.0, "Toggle past the divider must not shrink the picker")

            fixture.placeToggle(atX: 200, width: 32)
            let clamped = try XCTUnwrap(
                WorkSwitcherTitlebarHost.computeFrame(
                    in: fixture.titlebarView(),
                    window: fixture.window,
                    hosting: hosting
                )
            )
            XCTAssertEqual(clamped.width, 196, accuracy: 2.0, "Toggle inside the strip clamps maxX with a 4pt gap")
            XCTAssertGreaterThanOrEqual(clamped.width, WorkSwitcherTitlebarHost.minimumSwitcherWidth)

            fixture.placeToggle(atX: 40, width: 32)
            let narrowTitlebar = try fixture.titlebarView()
            XCTAssertNil(
                WorkSwitcherTitlebarHost.computeFrame(
                    in: narrowTitlebar,
                    window: fixture.window,
                    hosting: hosting
                ),
                "A strip narrower than the minimum usable width must fail so the sidebar keeps the picker"
            )

            let host = WorkSwitcherTitlebarHost()
            defer { host.detach() }
            XCTAssertFalse(
                host.update(
                    window: fixture.window,
                    content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                    isPresented: true
                ),
                "Install must report failure when computeFrame returns nil"
            )
        }
    }

    func testTitlebarIgnoresHiddenOrDetachedToggleGeometry() throws {
        let fixture = TitlebarHostFixture(sidebarWidth: 560)
        defer { fixture.close() }
        let titlebar = try fixture.titlebarView()
        let hosting = NSHostingView(rootView: AnyView(Text("Boss")))
        let toggle = try XCTUnwrap(fixture.window.toolbar?.items.first?.view)
        for width: CGFloat in [220, 560] {
            fixture.split.setPosition(width, ofDividerAt: 0)
            fixture.placeToggle(atX: 92, width: 32)
            toggle.isHidden = true
            let hidden = try XCTUnwrap(WorkSwitcherTitlebarHost.computeFrame(
                in: titlebar, window: fixture.window, hosting: hosting
            ))
            XCTAssertEqual(hidden.width, width, accuracy: 2,
                           "A hidden toolbar item must not leave the product picker collapsed")
            toggle.isHidden = false
            toggle.alphaValue = 0
            XCTAssertEqual(try XCTUnwrap(WorkSwitcherTitlebarHost.computeFrame(
                in: titlebar, window: fixture.window, hosting: hosting
            )).width, width, accuracy: 2)
            toggle.alphaValue = 1
            toggle.setFrameOrigin(NSPoint(x: 92, y: titlebar.bounds.maxY + 10))
            XCTAssertEqual(try XCTUnwrap(WorkSwitcherTitlebarHost.computeFrame(
                in: titlebar, window: fixture.window, hosting: hosting
            )).width, width, accuracy: 2)
            toggle.removeFromSuperview()
            let detached = try XCTUnwrap(WorkSwitcherTitlebarHost.computeFrame(
                in: titlebar, window: fixture.window, hosting: hosting
            ))
            XCTAssertEqual(detached.width, width, accuracy: 2,
                           "Detached toolbar item coordinates are not titlebar coordinates")
        }
    }

    func testFindTitlebarViewSearchesChildWindowsAndConvertsAcrossWindows() throws {
        let parent = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        parent.isReleasedWhenClosed = false
        defer { parent.close() }

        let child = NSWindow(
            contentRect: NSRect(x: 40, y: 80, width: 400, height: 80),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        child.isReleasedWhenClosed = false
        defer { child.close() }
        parent.addChildWindow(child, ordered: .above)

        let found = try XCTUnwrap(
            WorkSwitcherTitlebarHost.findTitlebarView(in: parent),
            "Native full-screen chrome can host the titlebar on a child window"
        )
        XCTAssertEqual(found.window, child)

        let source = NSView(frame: NSRect(x: 10, y: 5, width: 20, height: 10))
        parent.contentView?.addSubview(source)
        let converted = WorkSwitcherTitlebarHost.convert(source.bounds, from: source, to: found)
        let expected = {
            let inParent = source.convert(source.bounds, to: nil)
            let screen = parent.convertToScreen(inParent)
            let inChild = child.convertFromScreen(screen)
            return found.convert(inChild, from: nil)
        }()
        XCTAssertEqual(converted.origin.x, expected.origin.x, accuracy: 1.0)
        XCTAssertEqual(converted.origin.y, expected.origin.y, accuracy: 1.0)
        XCTAssertEqual(converted.size.width, expected.size.width, accuracy: 1.0)
        XCTAssertEqual(converted.size.height, expected.size.height, accuracy: 1.0)
    }

    func testFindTitlebarViewDoesNotStealAnotherWindowsFullScreenToolbar() {
        let owner = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 400, height: 300),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        owner.isReleasedWhenClosed = false
        defer { owner.close() }

        let other = FullScreenStyleMaskWindow(
            contentRect: NSRect(x: 200, y: 80, width: 800, height: 600),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        other.isReleasedWhenClosed = false
        defer { other.close() }

        XCTAssertNotNil(
            WorkSwitcherTitlebarHost.findTitlebarView(in: other),
            "The unrelated full-screen-named window must still expose its own titlebar"
        )
        XCTAssertNil(
            WorkSwitcherTitlebarHost.findTitlebarView(in: owner),
            "A window must not install into another window's FullScreen-named toolbar"
        )
        XCTAssertNotEqual(
            WorkSwitcherTitlebarHost.findTitlebarView(in: owner),
            WorkSwitcherTitlebarHost.findTitlebarView(in: other)
        )
    }

    func testTitlebarHostLabelFollowsNavigatorKanbanModeSwitch() throws {
        try withDefaults { defaults in
            let alpha = product("Alpha")
            let model = model(defaults)
            model.products = [alpha]
            model.selectWorkProduct(alpha.id)
            model.projectsByProductID[alpha.id] = [project("One")]
            model.toggleProjectFilter("One")
            model.setWorkViewMode(.kanban)
            model.presentationUpdates.flush()
            XCTAssertEqual(model.workProductSwitcherLabel, "Alpha")
            XCTAssertEqual(model.workSwitcherLabel, "Alpha · One")

            let fixture = TitlebarHostFixture(sidebarWidth: 280)
            defer { fixture.close() }
            let host = WorkSwitcherTitlebarHost()
            defer { host.detach() }
            XCTAssertTrue(
                host.update(
                    window: fixture.window,
                    content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                    isPresented: true
                )
            )
            let container = try XCTUnwrap(host.installedContainerView)

            XCTAssertEqual(try XCTUnwrap(switcherLabel(in: container)), "Switch product: Alpha")

            model.setWorkViewMode(.navigator)
            model.presentationUpdates.flush()
            host.update(
                window: fixture.window,
                content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                isPresented: true
            )
            XCTAssertEqual(try XCTUnwrap(switcherLabel(in: container)), "Switch product or project: Alpha · One")

            model.setWorkViewMode(.kanban)
            model.presentationUpdates.flush()
            host.update(
                window: fixture.window,
                content: AnyView(WorkSwitcherSidebarToolbarContent(model: model)),
                isPresented: true
            )
            XCTAssertEqual(try XCTUnwrap(switcherLabel(in: container)), "Switch product: Alpha")
        }
    }

    func testTitlebarHostedMenuUsesInjectedOpenAttentions() {
        withDefaults { defaults in
            let alpha = product("Alpha")
            let model = model(defaults)
            model.products = [alpha]
            model.selectWorkProduct(alpha.id)
            model.projectsByProductID[alpha.id] = [project("One")]
            model.toggleProjectFilter("One")
            model.applyEventForTest(.attentionGroupsList(
                productID: alpha.id,
                groups: [
                    AttentionGroup(
                        id: "atg_one",
                        productID: alpha.id,
                        shortID: nil,
                        kind: "question",
                        associationProjectID: "One",
                        associationTaskID: nil,
                        sourceKind: "design_doc",
                        sourceTaskID: nil,
                        sourceRunID: nil,
                        sourceDocPath: "docs/foo.md",
                        sourceDocRepoRemoteURL: nil,
                        sourceDocBranch: nil,
                        groupingKey: "k_one",
                        generation: 0,
                        state: "open",
                        producedArtifactKind: nil,
                        producedArtifactRef: nil,
                        createdAt: "2026-06-01T00:00:00Z",
                        actionedAt: nil,
                        dismissedAt: nil
                    ),
                ],
                members: []
            ))
            model.presentationUpdates.flush()
            XCTAssertGreaterThan(model.navigatorProjectAttentionCount, 0)
            XCTAssertTrue(WorkSwitcherMenu.choices(for: model).contains(.projectNotifications))

            var opened = 0
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 320, height: 420),
                styleMask: [.titled],
                backing: .buffered,
                defer: false
            )
            window.isReleasedWhenClosed = false
            let host = NSHostingView(rootView: WorkSwitcherMenu(
                model: model,
                openAttentions: { opened += 1 },
                dismiss: {}
            ))
            window.contentView = host
            defer { window.close() }
            pump(host)

            let choices = WorkSwitcherMenu.choices(for: model)
            let index = choices.firstIndex(of: .projectNotifications) ?? 0
            @MainActor func key(_ characters: String, code: UInt16) {
                let event = NSEvent.keyEvent(
                    with: .keyDown, location: .zero, modifierFlags: [],
                    timestamp: 0, windowNumber: window.windowNumber, context: nil,
                    characters: characters, charactersIgnoringModifiers: characters,
                    isARepeat: false, keyCode: code
                )!
                window.firstResponder?.keyDown(with: event)
                RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            }
            for _ in 0..<index {
                key("\u{F701}", code: 125)
            }
            key("\r", code: 36)
            XCTAssertEqual(opened, 1, "Titlebar-hosted picker must fire the injected open-attentions action")
        }
    }

    private func findSwitcherAccessibilityFrame<V: View>(
        in rootView: V,
        phasePrefix: String? = nil,
        phaseLog: SidebarSwitcherPhaseLog? = nil
    ) -> NSRect? {
        if let phasePrefix { phaseLog?.mark("\(phasePrefix):ax-enable") }
        return AccessibilityTestHelpers.withAccessibilityTree {
            autoreleasepool {
                if let phasePrefix { phaseLog?.mark("\(phasePrefix):mount-window") }
                let window = NSWindow(
                    contentRect: NSRect(x: 0, y: 0, width: 280, height: 400),
                    styleMask: [.titled], backing: .buffered, defer: false
                )
                window.isReleasedWhenClosed = false
                let host = NSHostingView(rootView: rootView.frame(width: 280, height: 400))
                window.contentView = host
                defer {
                    if let phasePrefix { phaseLog?.mark("\(phasePrefix):teardown-window") }
                    window.contentView = nil
                    window.close()
                }
                if let phasePrefix { phaseLog?.mark("\(phasePrefix):layout-runloop") }
                for _ in 0..<5 {
                    host.layoutSubtreeIfNeeded()
                    RunLoop.current.run(until: Date().addingTimeInterval(0.02))
                }
                if let phasePrefix { phaseLog?.mark("\(phasePrefix):ax-query") }
                guard let node = AccessibilityTestHelpers.findIdentifier("work.recentSwitcher", in: host) else {
                    return nil
                }
                return accessibilityFrame(of: node)
            }
        }
    }

    private func findSwitcherTopInset<V: View>(in rootView: V) -> CGFloat? {
        AccessibilityTestHelpers.withAccessibilityTree {
            autoreleasepool {
                let window = NSWindow(
                    contentRect: NSRect(x: 0, y: 0, width: 280, height: 400),
                    styleMask: [.titled], backing: .buffered, defer: false
                )
                window.isReleasedWhenClosed = false
                let host = NSHostingView(rootView: rootView.frame(width: 280, height: 400))
                window.contentView = host
                defer {
                    window.contentView = nil
                    window.close()
                }
                for _ in 0..<5 {
                    host.layoutSubtreeIfNeeded()
                    RunLoop.current.run(until: Date().addingTimeInterval(0.02))
                }
                guard let switcher = AccessibilityTestHelpers.findIdentifier("work.recentSwitcher", in: host),
                      let switcherFrame = accessibilityFrame(of: switcher)
                else { return nil }
                let hostFrame = host.accessibilityFrame()
                // AppKit screen coordinates have origin at bottom-left, so top inset is host.maxY - switcher.maxY.
                return hostFrame.maxY - switcherFrame.maxY
            }
        }
    }

    private func accessibilityFrame(of node: NSObject) -> NSRect? {
        if let accessible = node as? any NSAccessibilityProtocol {
            return accessible.accessibilityFrame()
        }
        let selector = NSSelectorFromString("accessibilityFrame")
        guard node.responds(to: selector) else { return nil }
        typealias Getter = @convention(c) (AnyObject, Selector) -> NSRect
        let getter = unsafeBitCast(node.method(for: selector), to: Getter.self)
        return getter(node, selector)
    }

    private func switcherLabel(in container: WorkSwitcherTitlebarContainer) -> String? {
        AccessibilityTestHelpers.withAccessibilityTree {
            pump(container.hosting)
            guard let node = AccessibilityTestHelpers.findIdentifier("work.recentSwitcher", in: container) else {
                return nil
            }
            return AccessibilityTestHelpers.label(of: node)
        }
    }

    private func pump(_ view: NSView) {
        for _ in 0..<8 {
            view.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
    }
}

/// Reports `.fullScreen` in its style mask without a real full-screen transition,
/// which AppKit forbids setting directly.
private final class FullScreenStyleMaskWindow: NSWindow {
    override var styleMask: NSWindow.StyleMask {
        get { super.styleMask.union(.fullScreen) }
        set { super.styleMask = newValue }
    }
}

/// A real `NSToolbar` reparents its item views under autolayout and aborts layout
/// when the test moves the toggle into the titlebar, so the fixture reports a stub
/// toolbar that only exposes the items the host inspects.
private final class StubToolbar: NSToolbar {
    private let stubItems: [NSToolbarItem]

    init(items: [NSToolbarItem]) {
        stubItems = items
        super.init(identifier: NSToolbar.Identifier("work-switcher-stub-\(UUID().uuidString)"))
    }

    override var items: [NSToolbarItem] { stubItems }
}

private final class ToolbarStubWindow: NSWindow {
    var stubToolbar: NSToolbar?

    override var toolbar: NSToolbar? {
        get { stubToolbar }
        set { stubToolbar = newValue }
    }
}

@MainActor
private final class TitlebarHostFixture {
    let window: NSWindow
    let split: NSSplitView
    private let toggleView: NSView
    private let toolbarDelegate: SidebarToggleToolbarDelegate

    init(sidebarWidth: CGFloat) {
        let window = ToolbarStubWindow(
            contentRect: NSRect(x: 0, y: 0, width: 900, height: 600),
            styleMask: [.titled, .closable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        let split = NSSplitView(frame: NSRect(x: 0, y: 0, width: 900, height: 600))
        split.isVertical = true
        let sidebar = NSView(frame: NSRect(x: 0, y: 0, width: sidebarWidth, height: 600))
        let detail = NSView(frame: NSRect(x: sidebarWidth + 1, y: 0, width: 900 - sidebarWidth - 1, height: 600))
        split.addArrangedSubview(sidebar)
        split.addArrangedSubview(detail)
        window.contentView = split
        split.setPosition(sidebarWidth, ofDividerAt: 0)
        split.layoutSubtreeIfNeeded()
        window.contentView?.superview?.layoutSubtreeIfNeeded()

        let toggleView = NSView(frame: NSRect(x: 400, y: 8, width: 32, height: 28))
        let toolbarDelegate = SidebarToggleToolbarDelegate(view: toggleView)
        window.stubToolbar = StubToolbar(items: [toolbarDelegate.item])

        self.window = window
        self.split = split
        self.toggleView = toggleView
        self.toolbarDelegate = toolbarDelegate
        placeToggle(atX: 400, width: 32)
    }

    func titlebarView() throws -> NSView {
        try XCTUnwrap(
            WorkSwitcherTitlebarHost.findTitlebarView(in: window),
            "Titled test window must expose NSTitlebarView"
        )
    }

    func placeToggle(atX x: CGFloat, width: CGFloat) {
        guard let titlebar = WorkSwitcherTitlebarHost.findTitlebarView(in: window) else { return }
        if toggleView.superview !== titlebar {
            titlebar.addSubview(toggleView)
        }
        toggleView.frame = NSRect(x: x, y: 8, width: width, height: 28)

    }

    func close() {
        window.close()
    }
}

@MainActor
private final class SidebarToggleToolbarDelegate: NSObject, NSToolbarDelegate {
    let item: NSToolbarItem

    init(view: NSView) {
        let item = NSToolbarItem(itemIdentifier: NSToolbarItem.Identifier("boss.sidebarToggle"))
        item.view = view
        self.item = item
        super.init()
    }

    func toolbarDefaultItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [item.itemIdentifier]
    }

    func toolbarAllowedItemIdentifiers(_ toolbar: NSToolbar) -> [NSToolbarItem.Identifier] {
        [item.itemIdentifier]
    }

    func toolbar(
        _ toolbar: NSToolbar,
        itemForItemIdentifier itemIdentifier: NSToolbarItem.Identifier,
        willBeInsertedIntoToolbar flag: Bool
    ) -> NSToolbarItem? {
        item
    }
}

private struct NavigatorSidebarTestHost: View {
    let model: ChatViewModel
    var showsSwitcherInSidebar: Bool = true
    @FocusState private var focus: NavigatorFocus?

    var body: some View {
        WorkNavigatorSidebar(model: model, focus: $focus, showsSwitcherInSidebar: showsSwitcherInSidebar)
    }
}

/// Emits unbuffered single-line phase markers to stderr so the active phase is
/// preserved in `test.log` even when the test runner is killed at a timeout.
@MainActor
private struct SidebarSwitcherPhaseLog {
    static let markerPrefix = "WORK_SWITCHER_SIDEBAR_ROW_PHASE"

    private let clock = ContinuousClock()
    private let startedAt: ContinuousClock.Instant
    private let writeBytes: (Data) -> Void

    init(
        writeBytes: @escaping (Data) -> Void = { data in
            try? FileHandle.standardError.write(contentsOf: data)
        }
    ) {
        startedAt = clock.now
        self.writeBytes = writeBytes
    }

    func mark(_ phase: String) {
        let elapsed = startedAt.duration(to: clock.now)
        let elapsedMs = max(
            0,
            Int64(elapsed.components.seconds) * 1_000
                + Int64(elapsed.components.attoseconds / 1_000_000_000_000_000)
        )
        let line = "\(Self.markerPrefix) phase=\(phase) elapsed_ms=\(elapsedMs) windows=\(NSApp.windows.count)\n"
        writeBytes(Data(line.utf8))
    }
}
