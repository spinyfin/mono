import AppKit
import Combine
import os.log
import SwiftUI
import UpdateCore

private let workBossPanelDefaultExpandedWidth: CGFloat = 380
private let workBossPanelMinWidth: CGFloat = 280
private let workBossPanelMaxWidth: CGFloat = 600
private let workBossPanelCollapsedWidth: CGFloat = 88
private let workBossPanelDividerHitWidth: CGFloat = 12

struct ContentView: View {
    // Production windows pass the stable identity explicitly. Observing the
    // entire model at this root schedules AppKit layout for every task payload,
    // even when the equatable window body does not run.
    var model: ChatViewModel? = nil
    var isWindowFullScreenOverride: Bool? = nil
    var body: some View {
        if let model {
            WindowContentView(model: model, isWindowFullScreenOverride: isWindowFullScreenOverride).equatable()
        } else {
            EnvironmentContentView(isWindowFullScreenOverride: isWindowFullScreenOverride)
        }
    }
}

/// Compatibility entry for existing capture harnesses that supply only an
/// environment object. The app and performance harness use explicit identity.
private struct EnvironmentContentView: View {
    var isWindowFullScreenOverride: Bool? = nil
    @EnvironmentObject private var model: ChatViewModel
    var body: some View {
        ContentView(model: model, isWindowFullScreenOverride: isWindowFullScreenOverride)
    }
}

/// The action set for the main-window coordinator recreate confirmation.
/// Extracted so the driver-switch path is identical in the real dialog and
/// in focused previews/captures.
struct CoordinatorModelRecreateActions: View {
    let confirmation: CoordinatorModelRecreateConfirmation
    let onConfirm: (Bool) -> Void
    let onCancel: () -> Void

    var body: some View {
        Button(confirmation.confirmButtonTitle, role: .destructive) {
            onConfirm(false)
        }
        if confirmation.driverChanged {
            Button(confirmation.forceSwitchButtonTitle, role: .destructive) {
                onConfirm(true)
            }
        }
        Button("Keep current session", role: .cancel) {
            onCancel()
        }
    }
}

/// Board payloads belong to the board's row observers, not the window root.
private struct WindowContentView: View, @MainActor Equatable {
    let model: ChatViewModel
    var isWindowFullScreenOverride: Bool? = nil
    @EnvironmentObject private var updateModel: UpdateModel
    @StateObject private var windowUpdates: WindowPresentationUpdates
    @StateObject private var fullScreenObserver = WindowFullScreenObserver()
    @StateObject private var titlebarInstall = WorkSwitcherTitlebarInstallState()

    init(model: ChatViewModel, isWindowFullScreenOverride: Bool? = nil) {
        self.model = model
        self.isWindowFullScreenOverride = isWindowFullScreenOverride
        _windowUpdates = StateObject(wrappedValue: WindowPresentationUpdates(model: model))
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.isWindowFullScreenOverride == rhs.isWindowFullScreenOverride
    }

    private var isWindowFullScreen: Bool {
        isWindowFullScreenOverride ?? fullScreenObserver.isFullScreen
    }

    private var switcherPlacement: WorkSwitcherPlacement? {
        WorkSwitcherToolbar.placement(
            navigationMode: model.navigationMode,
            isWorkSidebarHidden: model.isWorkSidebarHidden,
            isWindowFullScreen: isWindowFullScreen
        )
    }

    private var resolvedSwitcherPlacement: WorkSwitcherPlacement? {
        WorkSwitcherToolbar.resolvedPlacement(
            planned: switcherPlacement,
            titlebarMounted: titlebarInstall.isMounted
        )
    }
    #if canImport(GhosttyKit)
    @StateObject private var workersWorkspace = WorkersWorkspaceModel()
    @StateObject private var bossPane = BossPaneModel()
    #endif
    @StateObject private var updateQuitRequest = UpdateQuitRequest()
    @FocusState private var workSearchFocused: Bool
    // Shared by the navigator list (sidebar column) and its detail pane.
    @FocusState private var navigatorFocus: NavigatorFocus?
    // The hidden Work tree still contributes to the shared window toolbar.
    private var workSearchBinding: Binding<String> {
        Binding(
            get: { model.navigationMode == .work ? model.workSearchText : "" },
            set: { if model.navigationMode == .work { model.workSearchText = $0 } }
        )
    }
    @State private var showCoordinatorResetConfirmFromBanner = false
    @Environment(\.openWindow) private var openWindow

    private var navigationContent: some View {
        // Work and Agents stay mounted via opacity + hit-testing. Switching
        // either tree to `if navigationMode ==` would call
        // `GhosttyTerminalView.dismantleNSView` → `ghostty_surface_free` on
        // every tab change and `ghostty_surface_new` on the way back,
        // restarting every claude session (Agents worker panes) and the
        // coordinator pane (Work). Designs / Automations / Ideas have no
        // libghostty NSViews, so they sit behind `if`. Designs is also
        // structurally conditional because it contains its own
        // NavigationSplitView: two NSVs mounted concurrently share the same
        // NSWindow toolbar namespace and AppKit deduplicates their toggle
        // items, causing position thrash and a missing Designs sidebar. Only
        // one NSV may live in the tree at a time. Designs remounts cheaply
        // (filesystem reads only) so structural conditional is safe here.
        //
        // Hidden-tab layout cost is cut without unmounting: `WorkersDetailView`
        // is Equatable over workspace / live-state identity, visibility, and
        // the two live-status flags, so an unrelated `ChatViewModel` publish
        // (the kanban's usual invalidation) skips the Agents body. Off-page
        // and unplaced attached surfaces stay mounted at zero opacity.
        //
        // This ZStack must stay the root of the window's content: SwiftUI only
        // promotes a NavigationSplitView to the window's content view
        // controller when it is the root, and only then does the sidebar get
        // its native full-height material and column geometry. Chrome that
        // needs to sit above it goes in the titlebar accessory slot
        // (`windowTitlebarAccessory` below), never in a wrapping VStack.
        ZStack {
            NavigationSplitView(columnVisibility: model.workColumnVisibility) {
                Group {
                    if model.navigationMode == .work {
                        sidebar
                            .searchable(text: workSearchBinding, placement: .toolbar, prompt: "Search tasks…")
                            .searchFocused($workSearchFocused)
                    } else {
                        sidebar
                    }
                }
                .disabled(model.navigationMode != .work)
                .accessibilityHidden(model.navigationMode != .work)
                .toolbar(removing: .sidebarToggle)
            } detail: {
                detail
            }
            .toolbar(removing: .sidebarToggle)
            .compositorSurface(visible: model.navigationMode == .work)
            .opacity(model.navigationMode == .work ? 1 : 0)
            .allowsHitTesting(model.navigationMode == .work)
            .background {
                Button("Find tasks") { workSearchFocused = true }
                    .keyboardShortcut("f", modifiers: .command)
                    .hidden()
                    .disabled(model.navigationMode != .work)
            }
            .onChange(of: model.navigationMode) { _, mode in
                if mode != .work { workSearchFocused = false }
            }

            agentsView
                .compositorSurface(visible: model.navigationMode == .agents)
                .opacity(model.navigationMode == .agents ? 1 : 0)
                .allowsHitTesting(model.navigationMode == .agents)

            if model.navigationMode == .designs {
                DesignsView(chat: model)
            }

            if model.navigationMode == .automations {
                AutomationsView(model: model)
                    .background(Color(nsColor: .windowBackgroundColor).ignoresSafeArea())
            }

            if model.navigationMode == .ideas {
                IdeasView(chat: model)
            }
        }
    }

    private var configuredContent: some View {
        navigationContent
        // Chrome banners live in the window's titlebar-accessory slot: below
        // the toolbar, above the content, with AppKit shrinking
        // `contentLayoutRect` by the bar's own measured height. That reserves
        // real space for both split-view columns — the PRODUCT heading and the
        // kanban top edge are no longer painted under the bar — without
        // demoting the NavigationSplitView out of the window root, which is
        // what made the sidebar render as a floating inset panel (#2459).
        .task(id: model.isConnected) {
            guard model.isConnected else { return }
            while !Task.isCancelled {
                model.pollCriticalPriorityRequests()
                do { try await Task.sleep(for: .seconds(5)) } catch { return }
            }
        }
        .windowTitlebarAccessory(isPresented: hasChromeBanners) {
            chromeBanners
        }
        .background {
            WorkSwitcherTitlebarAnchor(
                model: model,
                observer: fullScreenObserver,
                install: titlebarInstall,
                isPresented: switcherPlacement == .sidebarToolbar,
                openWindow: openWindow
            )
            .frame(width: 0, height: 0)
        }
        .confirmationDialog(
            model.coordinatorModelRecreateConfirmation?.dialogTitle ?? "Restart Picard with a new model?",
            isPresented: Binding(
                get: { model.coordinatorModelRecreateConfirmation != nil },
                set: { if !$0 { model.cancelCoordinatorModelRecreate() } }
            ),
            titleVisibility: .visible
        ) {
            if let confirmation = model.coordinatorModelRecreateConfirmation {
                CoordinatorModelRecreateActions(
                    confirmation: confirmation,
                    onConfirm: { forceWithoutHandoff in
                        model.confirmCoordinatorModelRecreate(forceWithoutHandoff: forceWithoutHandoff)
                    },
                    onCancel: { model.cancelCoordinatorModelRecreate() }
                )
            }
        } message: {
            if let confirmation = model.coordinatorModelRecreateConfirmation {
                Text(confirmation.dialogMessage)
            }
        }
        // Same confirmed flow as the "Reset Coordinator Session…" control in
        // Settings ▸ Workers (identical copy, via CoordinatorResetCopy) — the
        // banner only offers the action, it never resets on a single click.
        .confirmationDialog(
            CoordinatorResetCopy.title,
            isPresented: $showCoordinatorResetConfirmFromBanner,
            titleVisibility: .visible
        ) {
            Button("Reset", role: .destructive) {
                model.resetCoordinator()
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(CoordinatorResetCopy.message)
        }
        .modifier(CoordinatorResetStatus(model: model))
        #if canImport(GhosttyKit)
        .task {
            // Wire the SwiftPM-only pane allocator into ChatViewModel
            // so EngineRequest events from the engine route through to
            // WorkersWorkspaceModel. Bazel builds without GhosttyKit
            // leave the handlers nil; ChatViewModel responds with
            // EngineToAppError::Internal in that path.
            model.paneAttachHandler = { [workspace = workersWorkspace] request in
                workspace.attachWorkerPane(request)
            }
            model.coordinatorPaneAttachHandler = { [boss = bossPane] request in
                boss.attach(request)
            }
            model.coordinatorSessionPreparationHandler = { [boss = bossPane] in
                boss.prepareSessionDirectory()
            }
            // Ideas "Send to Coordinator": paste + submit into the same
            // libghostty surface the coordinator pane above attaches to.
            // Three lines because the mechanism already exists
            // (`GhosttyTerminalHostView.submitText`) — see
            // `ChatViewModel.sendIdeaDraftToCoordinator`.
            model.sendToCoordinatorHandler = { [boss = bossPane] text in
                guard let hostView = boss.session?.hostView else { return false }
                hostView.submitText(text)
                return true
            }
            model.paneDetachHandler = { [workspace = workersWorkspace] runId in
                workspace.detachWorkerPane(runId: runId)
            }
            model.paneFocusHandler = { [workspace = workersWorkspace] runId in
                workspace.revealAgent(runId: runId)
            }
            model.paneListHostedHandler = { [workspace = workersWorkspace] in
                workspace.listHostedPanes()
            }
            // Agents view → engine: a live worker on a visible page has no
            // viewer; ask for `AttachWorkerPane` again (see
            // `WorkersWorkspaceModel.requestViewerAttach(forRuns:)`).
            workersWorkspace.onViewerAttachRequested = { [model] runId in
                model.requestWorkerPaneAttach(runId: runId)
            }
            // Finished Agents panes name their work item from the engine's
            // durable execution → work item → PR binding, not live state.
            workersWorkspace.onExecutionLabelsRequested = { [model] runIds in
                model.requestExecutionLabels(runIds: runIds)
            }
            model.executionLabelsInvalidatedHandler = { [workspace = workersWorkspace] in
                workspace.invalidateExecutionLabels()
            }
            model.executionLabelsHandler = { [workspace = workersWorkspace] labels in
                workspace.applyExecutionLabels(labels)
            }
            // Forward pool-config pushes from the engine so WorkersWorkspaceModel
            // always uses the engine's live pool sizes rather than independently-
            // maintained constants that drift when pool sizes change.
            model.panePoolConfigHandler = { [workspace = workersWorkspace] workerSlots, automationSlots, reviewSlots, _ in
                workspace.configureSlots(workerCount: workerSlots, automationCount: automationSlots, reviewCount: reviewSlots)
            }
            // Report sleep/wake recovery to the engine so a worker-pane
            // spawn stranded by the sleep redispatches immediately
            // instead of waiting for the next periodic sweep.
            GhosttyRuntime.shared.onDisplaysDidWake = { [model] in
                model.spawnCapabilityRestored()
            }
        }
        #endif
        .frame(minWidth: 860, minHeight: 560)
        .navigationTitle(model.selectedProduct?.name ?? "Boss")
        .task {
            // Hand the SwiftUI `openWindow` action to the view model
            // so its design-doc dispatch can open the in-app renderer
            // window. The view model can't reach `@Environment` from
            // its own scope; injecting via a closure is how all the
            // other view-model boundaries (pane allocator above,
            // urlOpener) cross the same line.
            model.designRendererOpener = { [openWindow] content in
                openWindow(id: "design-renderer", value: content)
            }
            model.asyncMarkdownViewerOpener = { [openWindow] in
                openWindow(id: "async-markdown-viewer")
            }
            model.reviewTerminalOpener = { [openWindow] in
                openWindow(id: "review-terminal")
            }
            model.startIfNeeded()
        }
        .toolbar {
            if model.navigationMode.hasNavigator {
                ToolbarItem(id: "boss.sidebarToggle", placement: .navigation) {
                    SidebarToolbarButton(
                        isEnabled: true,
                        action: model.toggleCurrentSidebar
                    )
                    .frame(width: 32, height: 28)
                }
            }
            if WorkSwitcherToolbar.isVisible(model: model) {
                ToolbarItem(placement: .navigation) { WorkSwitcherToolbar(model: model) }
                    .separatedFromNeighborGlass()
            }
            ToolbarItem(placement: .navigation) {
                NativeSegmentedPicker(
                    "Mode",
                    selection: Binding(
                        get: { model.navigationMode },
                        set: { model.setNavigationMode($0) }
                    ),
                    options: NavigationMode.allCases,
                    title: { $0.rawValue }
                )
                // Chosen toolbar width (440pt). sizeThatFits reports a
                // finite AppKit fitting size on NSToolbar's unbounded
                // measure pass.
                .frame(width: 440)
                .fixedSize()
            }

            // Agent-capture badge: isolation signal only
            // (`BossEnginePaths.isIsolatedInstance`). Lives in the toolbar
            // next to the mode picker — never in the banner stack
            // (ContentView chrome / ContentViewChrome), which is an active
            // merge-conflict surface. Custom Text+Capsule (not a glass
            // NSBezelStyle control) so it survives cacheDisplay under the
            // open FB20272917 glass-control blanking bug.
            if BossEnginePaths.isIsolatedInstance {
                ToolbarItem(placement: .navigation) {
                    Text("AGENT CAPTURE — isolated instance")
                        .font(.caption.weight(.semibold))
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(Capsule().fill(Color.orange.opacity(0.9)))
                        .foregroundStyle(.white)
                        .accessibilityIdentifier("boss.agentCaptureBadge")
                }
            }

            ToolbarItem {
                if model.navigationMode == .work {
                    Menu {
                        Button("New Product") {
                            model.presentCreateProduct()
                        }
                        .disabled(!model.isConnected)

                        Button("New Project") {
                            model.presentCreateProject()
                        }
                        .disabled(model.selectedProduct == nil || !model.isConnected)

                        Button("New Task") {
                            model.presentCreateTask()
                        }
                        .disabled(model.selectedProject == nil || !model.isConnected)

                        Button("New Chore") {
                            model.presentCreateChore()
                        }
                        .disabled(model.selectedProduct == nil || !model.isConnected)
                    } label: {
                        Label("New", systemImage: "plus")
                    }
                }
            }

            ToolbarItemGroup(placement: .primaryAction) {
                if model.navigationMode == .work {
                    WorkViewModePicker(model: model)
                    if model.navigator.mode == .kanban { WorkGroupToolbarMenu(model: model) }
                }
            }

            ToolbarItem(placement: .primaryAction) {
                AutomationPauseToolbarButton(model: model)
            }

            ToolbarItem(placement: .primaryAction) {
                NotificationsToolbarButton(model: model)
            }

            ToolbarItem(placement: .primaryAction) {
                BackgroundWorkToolbarButton(model: model)
            }

            ToolbarItem(placement: .primaryAction) {
                UpdateBadgeToolbarButton(updateModel: updateModel, quitRequest: updateQuitRequest)
            }
        }
    }

    var body: some View {
        let _ = windowUpdates.generation
        let _ = UIUpdateCounters.shared.recordWindowBodyEvaluation()
        configuredContent
        // `model.workErrorMessage` is deliberately NOT an `.alert` here: it
        // renders as the passive `WorkNoticeBanner` in `chromeBanners`
        // below. The two alerts that remain are decisions about an action
        // the user just took (pause override, merge with open revisions).
        .alert(
            "Dispatch is paused",
            isPresented: Binding(
                get: { model.pendingPauseOverrideConfirmation != nil },
                set: { newValue in
                    if !newValue {
                        model.cancelPauseOverrideDrag()
                    }
                }
            ),
            presenting: model.pendingPauseOverrideConfirmation,
            actions: { _ in
                Button("Cancel", role: .cancel) { model.cancelPauseOverrideDrag() }
                Button("Start Anyway") { model.confirmPauseOverrideDrag() }
            },
            message: { confirmation in
                Text(confirmation.alertMessage)
            }
        )
        .mergeRevisionConfirmationAlert(model: model, surface: .board)
        .sheet(item: Binding(get: { model.pendingWorkCreateRequest }, set: { model.pendingWorkCreateRequest = $0 })) { request in
            WorkCreateSheet(
                request: request,
                productDefaultRepoURL: productDefaultRepoURL(for: request),
                knownRepos: knownRepos(for: request),
                onCancel: { model.dismissWorkCreateRequest() },
                onCreate: { name, description, repoRemoteURL, goal, setAsDefault in
                    model.submitWorkCreateRequest(
                        request,
                        name: name,
                        description: description,
                        repoRemoteURL: repoRemoteURL,
                        goal: goal,
                        setAsProductDefault: setAsDefault
                    )
                }
            )
            .onAppear {
                switch request.kind {
                case .task(let productID, _), .chore(let productID):
                    model.loadRepositoryHistoryIfNeeded(productID: productID)
                case .product, .project:
                    break
                }
            }
        }
        .sheet(item: Binding(get: { model.pendingParkRequest }, set: { model.pendingParkRequest = $0 })) { request in
            ParkWorkItemSheet(
                request: request,
                onCancel: { model.dismissParkRequest() },
                onPark: { submission in model.submitPark(request, submission) }
            )
        }
        .sheet(isPresented: Binding(
            get: { model.plannerInspectorProjectID != nil },
            set: { if !$0 { model.closePlannerInspector() } }
        )) {
            if let projectID = model.plannerInspectorProjectID,
               let project = model.project(withID: projectID) {
                PlannerRunInspectorView(model: model, project: project)
            }
        }
        .sheet(isPresented: Binding(
            get: { model.editorialControlsProductID != nil && model.isEditorialControlsEnabled },
            set: { if !$0 { model.editorialControlsProductID = nil } }
        )) {
            if let productID = model.editorialControlsProductID {
                EditorialControlsSheet(
                    model: model,
                    productID: productID,
                    onDismiss: { model.editorialControlsProductID = nil }
                )
            }
        }
        .sheet(item: Binding(get: { model.pendingWorkEditRequest }, set: { model.pendingWorkEditRequest = $0 })) { request in
            WorkEditSheet(
                request: request,
                onCancel: { model.dismissWorkEditRequest() },
                onSave: { name, description, status, repoRemoteURL, goal, priority, prURL, workerBranchPrefix, docsRepo in
                    model.submitWorkEditRequest(
                        request,
                        name: name,
                        description: description,
                        status: status,
                        repoRemoteURL: repoRemoteURL,
                        goal: goal,
                        priority: priority,
                        prURL: prURL,
                        workerBranchPrefix: workerBranchPrefix,
                        docsRepo: docsRepo
                    )
                },
                onSetTracker: { kind, org, repo, projectNumber, reverseClose in
                    if case .product(let product) = request.item {
                        model.setProductExternalTracker(
                            productId: product.id,
                            kind: kind,
                            org: org,
                            repo: repo,
                            projectNumber: projectNumber,
                            reverseClose: reverseClose
                        )
                    }
                },
                onUnsetTracker: {
                    if case .product(let product) = request.item {
                        model.unsetProductExternalTracker(productId: product.id)
                    }
                },
                onSetMergeMechanism: { mechanism in
                    if case .product(let product) = request.item {
                        model.setProductMergeMechanism(productId: product.id, mechanism: mechanism)
                    }
                }
            )
            // Re-inject the model so the nested GitHubAccountSection (inside
            // ExternalTrackerSection) can read it via @EnvironmentObject;
            // sheet content does not always inherit the presenter's
            // environment objects.
            .environmentObject(model)
        }
        .onAppear {
            UpdateQuitSurfaceBinding.bindQuitReturned(updateQuitRequest, updateModel: updateModel)
        }
        .sheet(isPresented: Binding(
            get: { updateModel.showUpdateSheet },
            set: { newValue in
                if newValue {
                    UpdateQuitSurfaceBinding.willPresent(updateQuitRequest)
                }
                updateModel.showUpdateSheet = newValue
            }
        ), onDismiss: {
            UpdateQuitSurfaceBinding.didDismiss(updateQuitRequest)
        }) {
            UpdateResultSheet(requestQuit: {
                UpdateQuitSurfaceBinding.requestQuit(
                    updateQuitRequest,
                    isPresented: updateModel.showUpdateSheet
                ) {
                    updateModel.showUpdateSheet = false
                }
            })
                .environmentObject(updateModel)
        }
        .overlay(alignment: .topTrailing) {
            if let feedback = updateModel.manualCheckFeedback {
                UpdateStatusToast(feedback: feedback)
                    .padding(.top, 52)
                    .padding(.trailing, 16)
                    .transition(.opacity.combined(with: .offset(y: -8)))
            }
        }
        .animation(.easeInOut(duration: 0.2), value: updateModel.manualCheckFeedback)
        // Sheets and the update toast attach after `configuredContent`, so the
        // policy has to wrap them or they keep native spinners and unpathed
        // shadows.
        .compositorPolicy(CompositorPolicy(flags: model.featureFlags))
    }

    /// Whether any chrome banner has something to say right now. Drives
    /// whether the titlebar accessory is installed/visible at all, so a
    /// healthy window's titlebar is untouched. The coordinator-update
    /// banner is not chrome: it lives in the coordinator pane column.
    private var hasChromeBanners: Bool {
        (model.isConnected && !model.criticalPriorityRequests.isEmpty) || chromeBannersPresent(
            isConnected: model.isConnected,
            showConnectionLostBanner: model.showConnectionLostBanner,
            supervisionState: model.engineSupervisionState,
            hasHealthIssues: !model.bannerHealthIssues.isEmpty,
            hasDisconnectedActionNotice: model.disconnectedActionNotice != nil,
            hasWorkErrorMessage: model.workErrorMessage != nil,
            hasRollbackNotice: updateModel.rollbackNotice != nil
        )
    }

    /// Insertion-only: a banner slides down into the gap AppKit has just
    /// reserved. There is no removal half because there is nothing to play it
    /// in — when the last banner goes away the accessory is hidden in the same
    /// pass, collapsing the slot instantly.
    private var bannerTransition: AnyTransition {
        .asymmetric(insertion: .move(edge: .top).combined(with: .opacity), removal: .identity)
    }

    /// Chrome banners rendered in the titlebar accessory slot; they span the
    /// full window width (see `TitlebarAccessoryHost`), covering the band
    /// above both the sidebar and the detail column.
    /// Height is content-driven (Dynamic Type, multi-line wrap, expand); the
    /// accessory reports it to AppKit for both the windowed frame and
    /// `fullScreenMinHeight`, which reserves that much space above the content.
    @ViewBuilder
    private var chromeBanners: some View {
        VStack(spacing: 0) {
            if model.isConnected {
                CriticalPriorityBanner(model: model)
            }
            // A self-update whose first launch failed and was rolled back by the
            // relaunch watchdog. Persistent until dismissed or retried so a silent
            // "came back on the old version" can never happen again.
            if let rollback = updateModel.rollbackNotice {
                UpdateRollbackBanner(
                    record: rollback,
                    onRetry: {
                        if let version = VersionTuple.parse(rollback.version) {
                            updateModel.retryBlockedUpdate(version)
                        }
                    },
                    onDismiss: { updateModel.dismissRollbackNotice() }
                )
                .transition(bannerTransition)
            }
            if let notice = model.disconnectedActionNotice {
                HStack {
                    Label(notice, systemImage: "exclamationmark.triangle")
                    Spacer()
                    Button("Retry") { model.retryDisconnectedActions() }
                        .disabled(!model.isConnected || !model.hasUnsentActions)
                    if model.uncertainActionNotice != nil {
                        Button("Checked") { model.acknowledgeUncertainActions() }
                    }
                    Button("Discard") { model.dismissDisconnectedActions() }
                }
                .padding(8)
                .background(Color.orange.opacity(0.12))
            }
            // Failure reports with no more specific surface (engine
            // `work_error` replies, failed reveals, broken doc pointers).
            // Passive, dismissable banner that never takes focus.
            // See `WorkNoticeBanner`.
            if let notice = model.workErrorMessage {
                WorkNoticeBanner(
                    message: notice,
                    onDismiss: { model.dismissWorkErrorMessage() }
                )
                .transition(bannerTransition)
            }
            // Persistent chrome-level signal that the engine socket is
            // down. Only shown after we've connected at least once so
            // the banner doesn't flash on launch during the normal
            // initial-connect window. Transport errors are routed away
            // from `workErrorMessage` in `ChatViewModel.handle`. Also gated on
            // `showConnectionLostBanner` rather than the raw `isConnected`
            // flag: a drop that self-heals within `connectionLostBannerDelay`
            // (reconnect backoff starts at 0.5s) never surfaces this at
            // all, so a brief blip reads as silent self-healing rather than
            // a user-visible connection error.
            if shouldShowEngineUnreachableBanner(
                isConnected: model.isConnected,
                showConnectionLostBanner: model.showConnectionLostBanner,
                supervisionState: model.engineSupervisionState
            ) {
                EngineUnreachableBanner(
                    isRestarting: model.isRestartingEngine,
                    supervisionState: model.engineSupervisionState,
                    onRestart: { model.restartEngine() }
                )
                .transition(bannerTransition)
            }
            // Connection is up but the engine reports a degraded
            // condition (missing ANTHROPIC_API_KEY, dispatch paused,
            // syspolicyd wedged, etc.). Surface as a first-class
            // affordance so operators can't miss it (#699).
            if model.isConnected, !model.bannerHealthIssues.isEmpty {
                EngineHealthBanner(
                    issues: model.bannerHealthIssues,
                    onUnpauseDispatch: { model.resumeDispatch() }
                )
                .transition(bannerTransition)
            }
        }
        // Scoped to the banner stack rather than applied to the whole body:
        // animating the body meant every health report re-animated the
        // AppKit-backed split view subtree, not just the bar.
        .animation(.easeInOut(duration: 0.15), value: model.showConnectionLostBanner)
        .animation(.easeInOut(duration: 0.15), value: model.engineSupervisionState)
        .animation(.easeInOut(duration: 0.15), value: model.bannerHealthIssues)
        .animation(.easeInOut(duration: 0.15), value: model.workErrorMessage)
        .animation(.easeInOut(duration: 0.15), value: updateModel.rollbackNotice)
    }

    private var sidebar: some View {
        workSidebar
            .navigationSplitViewColumnWidth(min: 220, ideal: 280, max: 360)
            .overlay(alignment: .trailing) {
                // Cursor feedback only; native NSSplitView splitter handles drag.
                Color.clear
                    .frame(width: 6)
                    .pointerStyle(.frameResize(position: .trailing))
            }
    }

    /// Look up the parent product's default repo URL for a pending
    /// create request, used by `WorkCreateSheet` to pick the repo
    /// field's render mode (design Q10). Product / project requests
    /// have no parent-product-default context that's relevant to the
    /// repo field, so we return `nil` there.
    private func productDefaultRepoURL(for request: WorkCreateRequest) -> String? {
        switch request.kind {
        case .product, .project:
            return nil
        case .task(let productID, _), .chore(let productID):
            return model.productDefaultRepoURL(productID)
        }
    }

    /// Empirical known-repo set for the parent product of a pending
    /// create request. Empty for product / project requests — neither
    /// form surfaces a recent-repos picker.
    private func knownRepos(for request: WorkCreateRequest) -> [String] {
        switch request.kind {
        case .product, .project:
            return []
        case .task(let productID, _), .chore(let productID):
            return model.knownReposForProduct(productID)
        }
    }

    private var detail: some View {
        workDetail
            .background(Color(nsColor: .windowBackgroundColor))
    }

    private var agentsView: some View {
        // Agents is the only top-level mode that isn't a NavigationSplitView,
        // so its content frame stops at the safe-area inset below the title
        // bar. The Work mode's sidebar uses the sidebar material that bleeds
        // up into that title bar region; with `.opacity(0)` the SwiftUI layer
        // is hidden but the title-bar strip directly above the sidebar
        // column is still visible chrome. Painting the agents background
        // through the safe area covers that strip so the Work sidebar's
        // top sliver doesn't show through when Agents is active.
        #if canImport(GhosttyKit)
        ParentSizedPanel(content: WorkersDetailView(
            workspace: workersWorkspace,
            liveStates: model.liveWorkerStates,
            remotePanes: model.remotePaneViewer,
            isVisible: model.navigationMode == .agents,
            conversations: model.workerConversations,
            onRevealWorkItem: { workItemId, productId in
                model.revealWorkCard(workItemId, productID: productId)
            }
        ))
            .background(Color(nsColor: .windowBackgroundColor).ignoresSafeArea())
        #else
        VStack(alignment: .leading, spacing: 12) {
            Text("Agents mode requires GhosttyKit.")
                .font(.title3.weight(.semibold))
            Text("Run `tools/boss/app-macos/scripts/bootstrap-ghosttykit.sh` and rebuild with SwiftPM.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Spacer()
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor).ignoresSafeArea())
        #endif
    }

    /// The Work sidebar column holds one navigator: the project list in
    /// Kanban mode, the work navigator in Navigator mode (with the product
    /// picker pinned at the top whenever active products exist).
    @ViewBuilder
    private var workSidebar: some View {
        ParentSizedPanel(content: HostedWorkSidebar(
            model: model,
            showsSwitcherInSidebar: resolvedSwitcherPlacement == .sidebar,
            isNavigator: model.navigator.mode == .navigator,
            navigatorFocus: $navigatorFocus
        ))
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var workDetail: some View {
        HStack(spacing: 0) {
            workMainContent
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            workBossPanel
        }
    }

    private var workMainContent: some View {
        Group {
            switch workMainPresentation(
                load: model.productListLoad,
                activeProductIDs: model.activeProducts.map(\.id),
                selectedProductID: model.selectedProduct?.id
            ) {
            case .loadingProducts(let since):
                ProductListLoadingView(
                    isConnected: model.isConnected,
                    since: since,
                    supervisionState: model.engineSupervisionState,
                    isRestarting: model.isRestartingEngine,
                    onRestart: { model.restartEngine() }
                )
            case .productsFailed(let message):
                ProductListFailedView(message: message, isConnected: model.isConnected) {
                    model.requestProductList()
                }
            case .noProducts:
                VStack(alignment: .leading, spacing: 10) {
                    Text("No work items yet")
                        .font(.title2.weight(.semibold))
                    Text("Create a product to start organizing projects, tasks, and chores.")
                        .foregroundStyle(.secondary)
                    Button("New Product") {
                        model.presentCreateProduct()
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
                .padding(24)
            case .board:
                if let product = model.selectedProduct {
                    selectedProductBoard(product)
                }
            case .selectProduct:
                VStack(alignment: .leading, spacing: 10) {
                    Text("Select a product")
                        .font(.title3.weight(.semibold))
                    Text(WorkSwitcherToolbar.selectProductInstruction(placement: resolvedSwitcherPlacement))
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .center)
                .padding(24)
            }
        }
    }

    private func selectedProductBoard(_ product: WorkProduct) -> some View {
        VStack(spacing: 0) {
            if let query = model.activeWorkSearchQuery {
                WorkFilterBanner(query: query) {
                    model.workSearchText = ""
                }
            }
            switch boardMainPresentation(isBoardLoaded: model.isBoardLoaded(product.id)) {
            case .loaded:
                BoardRefreshOverlay {
                    ZStack {
                        workBoard()
                            .compositorSurface(visible: model.navigator.mode == .kanban)
                            .opacity(model.navigator.mode == .kanban ? 1 : 0)
                            .allowsHitTesting(model.navigator.mode == .kanban)
                            .disabled(model.navigator.mode != .kanban)
                            .accessibilityHidden(model.navigator.mode != .kanban)
                        if model.navigator.mode == .navigator {
                            #if canImport(GhosttyKit)
                            WorkNavigatorPane(model: model, workspace: workersWorkspace, focus: $navigatorFocus)
                                .equatable()
                            #else
                            WorkNavigatorPane(model: model, focus: $navigatorFocus).equatable()
                            #endif
                        }
                    }
                } banner: {
                    WorkBoardLoadStatus(model: model, productID: product.id, loaded: true)
                        .id(product.id)
                }
            case .loading:
                WorkBoardLoadStatus(model: model, productID: product.id, loaded: false)
                    .id(product.id)
            }
        }
    }

    private var workBossPanel: some View {
        let isCollapsed = model.isBossPanelCollapsed
        let expandedWidth = model.bossPanelWidth

        return VStack(spacing: 0) {
            // Informational, not a fault: lives in this column rather than
            // window chrome so the kanban, sidebar, and toolbar stay put.
            // Same trigger while collapsed: the 88pt strip shows a compact
            // glyph; expanding restores the copy and Reset control.
            if model.isConnected, model.hasCoordinatorUpdateAvailable {
                CoordinatorUpdateBanner(
                    installedClaudeVersion: model.coordinatorUpdateAvailable,
                    installedAdapterVersion: model.coordinatorAdapterUpdateAvailable,
                    willAutoUpgradeWhenIdle: model.attachedCoordinatorBackend == .chat
                        && model.isCoordinatorAutoUpgradeEnabled,
                    onReset: {
                        model.logCoordinatorReset("gesture", source: "update_banner")
                        showCoordinatorResetConfirmFromBanner = true
                    },
                    isCollapsed: isCollapsed
                )
            }

            CoordinatorPaneTitlebar(
                model: model,
                isCollapsed: isCollapsed,
                onToggleCollapsed: { model.toggleBossPanelCollapsed() }
            )

            ZStack(alignment: .leading) {
                WorkBossPanelBody(
                    bossPane: bossPane,
                    coordinatorChat: model.coordinatorChat,
                    expandedWidth: expandedWidth,
                    isCollapsed: isCollapsed,
                    isSurfaceVisible: model.navigationMode == .work && !isCollapsed
                ).equatable()

                if isCollapsed {
                    VStack {
                        Spacer(minLength: 0)
                        Text("Picard")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .rotationEffect(.degrees(-90))
                        Spacer(minLength: 0)
                    }
                    .frame(width: workBossPanelCollapsedWidth)
                    .frame(maxHeight: .infinity)
                }
            }
            .frame(maxHeight: .infinity)
            .clipped()
        }
        .frame(width: isCollapsed ? workBossPanelCollapsedWidth : expandedWidth)
        .frame(maxHeight: .infinity)
        .background(Color(nsColor: .windowBackgroundColor))
        .overlay(alignment: .leading) {
            if !isCollapsed {
                ResizeDivider(
                    currentWidth: model.bossPanelWidth,
                    minWidth: workBossPanelMinWidth,
                    maxWidth: workBossPanelMaxWidth,
                    onWidthChanged: { newWidth in
                        model.setBossPanelWidth(newWidth)
                    }
                )
                // Constrain the overlay to a narrow grab strip at
                // the leading edge of the Boss pane. Without this,
                // SwiftUI's overlay fills the whole pane and the
                // divider's tracking area covers everything: cursor
                // stays resize-left-right everywhere and clicks
                // intercept the libghostty surface so the Boss pane
                // never gains keyboard focus.
                //
                // The strip can't extend left of the Boss pane's
                // bounds — those clicks would land on the workMain
                // sibling instead of bubbling down to this overlay
                // (NSView hit testing is bounded by parent bounds).
                // 12pt wide on the Boss-pane side gives a much
                // easier-to-grip target than 6pt while still being
                // a small fraction of the panel.
                .frame(width: workBossPanelDividerHitWidth)
            } else {
                Rectangle()
                    .fill(Color(nsColor: .separatorColor))
                    .frame(width: 1)
            }
        }
        .animation(.snappy(duration: 0.18), value: model.isBossPanelCollapsed)
    }

    private func workBoard() -> some View {
        ParentSizedPanel(content: StyledWorkBoard(model: model))
            .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

}

/// Sidebar lists belong in their own layout graph so a window-key invalidation
/// does not walk every project row inside the window host.
private struct HostedWorkSidebar: View, @MainActor Equatable {
    let model: ChatViewModel
    let showsSwitcherInSidebar: Bool
    let isNavigator: Bool
    var navigatorFocus: FocusState<NavigatorFocus?>.Binding

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model
            && lhs.showsSwitcherInSidebar == rhs.showsSwitcherInSidebar
            && lhs.isNavigator == rhs.isNavigator
    }

    var body: some View {
        if isNavigator {
            WorkNavigatorSidebar(
                model: model,
                focus: navigatorFocus,
                showsSwitcherInSidebar: showsSwitcherInSidebar
            ).equatable()
        } else {
            WorkSidebarView(model: model, showsSwitcherInSidebar: showsSwitcherInSidebar).equatable()
        }
    }
}

/// Defaults notifications for board style belong to the board subtree. Keeping
/// AppStorage here prevents unrelated defaults writes from evaluating window
/// chrome or the chat host; the equatable board still gates unchanged styles.
private struct StyledWorkBoard: View, @MainActor Equatable {
    let model: ChatViewModel
    @AppStorage(KanbanBoardStyle.storageKey, store: BossDefaults.store) private var style: KanbanBoardStyle = .productDefault

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model
    }

    var body: some View {
        WorkBoardView(model: model, style: style).equatable()
    }
}

/// Switches the Work-mode Boss panel body between the native SwiftUI chat
/// panel and the terminal viewer while isolating `CoordinatorChatModel`
/// observations from `ContentView` and the Kanban board.
private struct WorkBossPanelBody: View, @MainActor Equatable {
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.bossPane === rhs.bossPane && lhs.coordinatorChat === rhs.coordinatorChat
            && lhs.expandedWidth == rhs.expandedWidth && lhs.isCollapsed == rhs.isCollapsed
            && lhs.isSurfaceVisible == rhs.isSurfaceVisible
    }

    @ObservedObject var bossPane: BossPaneModel
    let coordinatorChat: CoordinatorChatModel
    @StateObject private var chatVisible: WorkPresentationValue<Bool>
    let expandedWidth: CGFloat
    let isCollapsed: Bool
    let isSurfaceVisible: Bool

    init(bossPane: BossPaneModel, coordinatorChat: CoordinatorChatModel,
         expandedWidth: CGFloat, isCollapsed: Bool, isSurfaceVisible: Bool) {
        self.bossPane = bossPane
        self.coordinatorChat = coordinatorChat
        self.expandedWidth = expandedWidth
        self.isCollapsed = isCollapsed
        self.isSurfaceVisible = isSurfaceVisible
        _chatVisible = StateObject(wrappedValue: WorkPresentationValue(
            initial: coordinatorChat.shouldShowInWorkPanel,
            publisher: coordinatorChat.$isBackendActive.combineLatest(coordinatorChat.$failureReason)
                .map { active, failure in active || failure != nil }))
    }

    var body: some View {
        if bossPane.activeBackend == .chat || chatVisible.value {
            if !isCollapsed {
                HostedCoordinatorChatPanel(model: coordinatorChat)
                    .frame(width: expandedWidth)
                    .frame(maxHeight: .infinity, alignment: .topLeading)
                    .onChange(of: isSurfaceVisible, initial: true) { _, visible in
                        coordinatorChat.notePanelSurfaceVisible(visible)
                    }
            }
        } else {
            // The boss terminal is always mounted, even while the panel is
            // collapsed. This preserves the tmux client and
            // prevents a visual reset when the panel expands again.
            //
            //   1. A structural `if`/`else` that excludes
            //      BossPaneTerminalView in the collapsed branch
            //      deinits GhosttyTerminalHostView; its deinit
            //      calls ghostty_surface_free, ending its attached tmux
            //      client. The engine-owned coordinator remains alive,
            //      but the user would lose this viewer's scrollback.
            //   2. Shrinking the surface to the 88pt collapsed
            //      strip width would SIGWINCH claude to ~10
            //      columns and reflow its TUI; the session
            //      survives but the visible buffer comes back
            //      mangled. Pinning the terminal's frame to the
            //      expanded width and clipping the outer panel
            //      keeps the surface size stable across collapse.
            #if canImport(GhosttyKit)
            BossPaneTerminalView(
                boss: bossPane,
                isSurfaceVisible: isSurfaceVisible
            )
                .frame(width: expandedWidth)
                .frame(maxHeight: .infinity)
                .opacity(isCollapsed ? 0 : 1)
                .allowsHitTesting(!isCollapsed)
            #else
            VStack(alignment: .leading, spacing: 8) {
                Text("Boss pane requires GhosttyKit.")
                    .font(.callout.weight(.medium))
                Text("Run `tools/boss/app-macos/scripts/bootstrap-ghosttykit.sh` and rebuild with SwiftPM.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer()
            }
            .padding(14)
            .frame(width: expandedWidth)
            .frame(maxHeight: .infinity, alignment: .topLeading)
            .opacity(isCollapsed ? 0 : 1)
            .allowsHitTesting(!isCollapsed)
            #endif
        }
    }
}

/// Refresh progress is local to the indicator, not the window or chat.
private struct WorkBoardLoadStatus: View {
    let model: ChatViewModel
    let productID: String
    let loaded: Bool
    @StateObject private var presentation: WorkPresentationValue<BoardLoadPresentation>

    init(model: ChatViewModel, productID: String, loaded: Bool) {
        self.model = model
        self.productID = productID
        self.loaded = loaded
        _presentation = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            BoardLoadPresentation(refreshing: model.boardLoad.isRefreshing(productID),
                since: model.boardLoad.waitingSince(productID), progress: model.boardLoad.progress(for: productID),
                failed: model.boardLoad.hasFailed(productID), connected: model.isConnected)
        })
    }

    var body: some View {
        let state = presentation.value
        if loaded {
            DelayedBoardRefreshBanner(isRefreshing: state.refreshing, since: state.since,
                progress: state.progress, failed: state.failed, isConnected: state.connected,
                retry: { model.refetchBoard(productID: productID) })
        } else {
            BoardLoadingView(isConnected: state.connected, since: state.since, progress: state.progress,
                failed: state.failed, retry: { model.refetchBoard(productID: productID) })
        }
    }
}

private struct BoardLoadPresentation: Equatable {
    let refreshing: Bool
    let since: Date?
    let progress: BoardLoadProgress?
    let failed: Bool
    let connected: Bool
}

/// Chat owns a separate layout graph. Composer measurements and transcript
/// scrolling must not remeasure the board, and board rows must not remeasure
/// the chat. The parent supplies the panel size; content has no intrinsic-size
/// feedback into the window's split view.
struct HostedCoordinatorChatPanel: View {
    let model: CoordinatorChatModel
    @Environment(\.coordinatorChatRenderProbe) private var renderProbe
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.coordinatorChatDetailsStartExpanded) private var detailsExpanded
    @State private var chromeHeight: CGFloat?

    private var content: HostedCoordinatorChatContent {
        HostedCoordinatorChatContent(
            model: model,
            colorScheme: colorScheme,
            detailsExpanded: detailsExpanded,
            renderProbe: renderProbe
        )
    }

    var body: some View {
        VStack(spacing: 0) {
            ParentSizedPanel(content: content)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            ParentSizedPanel(
                content: HostedCoordinatorChatChrome(
                    model: model,
                    colorScheme: colorScheme,
                    onHeightChanged: { nextHeight in
                        if nextHeight.isFinite, nextHeight > 1,
                           abs(nextHeight - (chromeHeight ?? 0)) >= 0.5
                        {
                            DispatchQueue.main.async {
                                if abs(nextHeight - (chromeHeight ?? 0)) >= 0.5 {
                                    chromeHeight = nextHeight
                                }
                            }
                        }
                    }
                ),
                intrinsicHeight: true,
                heightOverride: chromeHeight
            )
        }
        .background(Color(nsColor: .textBackgroundColor))
        .onKeyPress(.escape) {
            model.requestStop() ? .handled : .ignored
        }
        .onAppear { model.notePanelMounted(true) }
        .onDisappear { model.notePanelMounted(false) }
    }
}

/// A parent-sized surface owns its layout graph. Reuse the chat isolation
/// boundary for Agents so status text cannot remeasure sibling surfaces.
struct ParentSizedPanel<Content: View & Equatable>: NSViewRepresentable {
    let content: Content
    var intrinsicHeight = false
    var heightOverride: CGFloat? = nil
    @Environment(\.compositorPolicy) private var compositorPolicy
    @Environment(\.compositorSurfaceVisible) private var surfaceVisible
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.compositorReduceMotion) private var inheritedReduceMotion
    @Environment(\.colorScheme) private var colorScheme

    private var root: ParentSizedPanelContent<Content> {
        ParentSizedPanelContent(
            content: content,
            colorScheme: colorScheme,
            compositorPolicy: compositorPolicy,
            surfaceVisible: surfaceVisible,
            reduceMotion: reduceMotion || inheritedReduceMotion
        )
    }

    func makeNSView(context: Context) -> AppIdleHostingView<ParentSizedPanelContent<Content>> {
        let host = AppIdleHostingView(rootView: root)
        host.sizingOptions = []
        return host
    }

    func updateNSView(_ host: AppIdleHostingView<ParentSizedPanelContent<Content>>, context: Context) {
        if let heightOverride, heightOverride > 1 {
            host.lastReportedHeight = heightOverride
        }
        if host.rootView != root { host.rootView = root }
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: AppIdleHostingView<ParentSizedPanelContent<Content>>, context: Context) -> CGSize? {
        if intrinsicHeight {
            guard let width = proposal.width, width.isFinite else { return nil }
            if let heightOverride, heightOverride > 1 {
                nsView.lastReportedHeight = heightOverride
                return CGSize(width: width, height: heightOverride)
            }
            if nsView.lastReportedHeight <= 1 {
                let measured = nsView.fittingSize.height
                nsView.lastReportedHeight = measured.isFinite && measured > 1 ? measured : 104
            }
            return CGSize(width: width, height: nsView.lastReportedHeight)
        }
        guard let width = proposal.width, let height = proposal.height, width.isFinite, height.isFinite else { return nil }
        return CGSize(width: width, height: height)
    }
}

struct ParentSizedPanelContent<Content: View & Equatable>: View, @MainActor Equatable {
    let content: Content
    let colorScheme: ColorScheme
    var compositorPolicy = CompositorPolicy()
    var surfaceVisible = true
    var reduceMotion = false

    var body: some View {
        content.environment(\.colorScheme, colorScheme)
            .compositorPolicy(compositorPolicy)
            .environment(\.compositorSurfaceVisible, surfaceVisible)
            .environment(\.compositorReduceMotion, reduceMotion)
    }
}

/// Composer and status live in their own hosting view so a window-key
/// invalidation does not remeasure the transcript, and typing does not
/// remeasure the board, transcript, or window chrome.
struct HostedCoordinatorChatChrome: View, @MainActor Equatable {
    let model: CoordinatorChatModel
    let colorScheme: ColorScheme
    var onHeightChanged: (CGFloat) -> Void = { _ in }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.colorScheme == rhs.colorScheme
    }

    var body: some View {
        CoordinatorChatInputChrome(model: model, onHeightChanged: onHeightChanged)
            .environment(\.coordinatorChatTailFollowControl, model.tailFollowControl)
            .environment(\.coordinatorChatToolRunExpansion, model.toolRunExpansion)
            .environment(\.openURL, model.openURLAction)
            .environment(\.coordinatorChatAgentStatusClock, model.viewSlices.chrome.usesAgentStatusClock)
            .environment(\.colorScheme, colorScheme)
            .bossMarkdown()
    }
}

struct HostedCoordinatorChatContent: View, @MainActor Equatable {
    let model: CoordinatorChatModel
    let colorScheme: ColorScheme
    let detailsExpanded: Bool
    var renderProbe: CoordinatorChatRenderProbe? = nil

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.colorScheme == rhs.colorScheme
            && lhs.detailsExpanded == rhs.detailsExpanded
            && lhs.renderProbe === rhs.renderProbe
    }

    var body: some View {
        CoordinatorChatPanelContent(model: model)
            .environment(\.coordinatorChatRenderProbe, renderProbe)
            .environment(\.coordinatorChatTailFollowControl, model.tailFollowControl)
            .environment(\.coordinatorChatToolRunExpansion, model.toolRunExpansion)
            .environment(\.openURL, model.openURLAction)
            .environment(\.colorScheme, colorScheme)
            .environment(\.coordinatorChatDetailsStartExpanded, detailsExpanded)
            .bossMarkdown()
            .background(Color(nsColor: .textBackgroundColor))
    }
}
