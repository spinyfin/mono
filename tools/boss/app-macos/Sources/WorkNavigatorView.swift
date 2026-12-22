import SwiftUI

enum NavigatorFocus: Hashable {
    case row(String), section(NavigatorSection), detail
}

/// The navigator list and its detail side by side, for hosts that have no
/// split view of their own (component fixtures and tests). The main window
/// instead mounts `WorkNavigatorList` in its sidebar column and
/// `WorkNavigatorPane` in its detail column.
struct WorkNavigatorView: View, @MainActor Equatable {
    let model: ChatViewModel
    var workspace: WorkersWorkspaceModel? = nil
    var registry: NavigatorDetailRegistry? = nil
    @FocusState private var focus: NavigatorFocus?

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.model === rhs.model && lhs.workspace === rhs.workspace }

    var body: some View {
        HSplitView {
            VStack(spacing: 0) {
                if !model.activeProducts.isEmpty {
                    WorkSwitcherSidebarHeader(model: model, productsOnly: false)
                }
                WorkNavigatorList(model: model, focus: $focus)
                    .equatable()
            }
            .frame(minWidth: 260, idealWidth: 360, maxWidth: 520)
            WorkNavigatorPane(model: model, workspace: workspace, registry: registry, focus: $focus)
                .equatable()
        }
        .background(Color(nsColor: .windowBackgroundColor))
    }
}

/// The selected work item's detail: the main area in navigator mode.
struct WorkNavigatorPane: View, @MainActor Equatable {
    let model: ChatViewModel
    let workspace: WorkersWorkspaceModel?
    let registry: NavigatorDetailRegistry
    let focus: FocusState<NavigatorFocus?>.Binding
    @StateObject private var state: WorkPresentationValue<NavigatorPaneValue>

    init(
        model: ChatViewModel, workspace: WorkersWorkspaceModel? = nil,
        registry: NavigatorDetailRegistry? = nil, focus: FocusState<NavigatorFocus?>.Binding
    ) {
        self.model = model
        self.workspace = workspace
        self.registry = registry ?? .navigator(workspace: workspace)
        self.focus = focus
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            NavigatorPaneValue(model: model)
        })
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.model === rhs.model && lhs.workspace === rhs.workspace }

    var body: some View {
        let value = state.value
        return VStack(spacing: 0) {
            if !value.isConnected {
                Text("Disconnected — showing the last snapshot. Changes are unavailable until reconnect.")
                    .font(.callout).foregroundStyle(.secondary).padding(8)
            }
            if let message = value.compatibilityMessage {
                VStack(spacing: 12) {
                    Text(message)
                    Button("Use Kanban") { model.setWorkViewMode(.kanban) }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                WorkNavigatorDetail(model: model, registry: registry)
                    .equatable()
                    .frame(minWidth: 280, maxWidth: .infinity, maxHeight: .infinity)
                    .focusable().focused(focus, equals: .detail)
                    .onKeyPress(.escape) {
                        guard let id = model.navigator.selectedRootID else { return .ignored }
                        if model.navigatorVisibleRows.contains(where: { $0.id == id }) {
                            focus.wrappedValue = .row(id)
                        } else if let root = model.navigatorSelectedTask {
                            focus.wrappedValue = .section(model.navigatorSection(for: root))
                        }
                        return .handled
                    }
            }
        }
        .environmentObject(model)
        // History loading lives here rather than on the list: the list is
        // unmounted from view whenever the sidebar is collapsed.
        .onAppear { model.ensureDoneHistoryLoaded() }
        .onChange(of: value.isConnected) { _, connected in
            if connected { model.refreshDoneHistory() }
        }
        .onChange(of: value.scopeKey) { _, _ in model.ensureDoneHistoryLoaded() }
    }
}

struct NavigatorSidebarValue: Equatable {
    let hasActiveProducts: Bool
    let presentation: NavigatorSidebarPresentation

    @MainActor
    init(model: ChatViewModel) {
        let activeProductIDs = model.activeProducts.map(\.id)
        hasActiveProducts = !activeProductIDs.isEmpty
        let main = workMainPresentation(
            load: model.productListLoad,
            activeProductIDs: activeProductIDs,
            selectedProductID: model.selectedProduct?.id
        )
        presentation = navigatorSidebarPresentation(
            main: main,
            isBoardLoaded: { model.isBoardLoaded($0) }
        )
    }
}

/// The Work sidebar column in Navigator mode: keeps the product/project picker
/// at the top whenever active products exist, above the loading, empty, and
/// compatibility gates for the task list below.
struct WorkNavigatorSidebar: View, @MainActor Equatable {
    let model: ChatViewModel
    let focus: FocusState<NavigatorFocus?>.Binding
    var showsSwitcherInSidebar: Bool = true
    @StateObject private var state: WorkPresentationValue<NavigatorSidebarValue>

    init(
        model: ChatViewModel,
        focus: FocusState<NavigatorFocus?>.Binding,
        showsSwitcherInSidebar: Bool = true
    ) {
        self.model = model
        self.focus = focus
        self.showsSwitcherInSidebar = showsSwitcherInSidebar
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            NavigatorSidebarValue(model: model)
        })
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.model === rhs.model && lhs.showsSwitcherInSidebar == rhs.showsSwitcherInSidebar
    }

    var body: some View {
        let value = state.value
        VStack(spacing: 0) {
            if value.hasActiveProducts && showsSwitcherInSidebar {
                WorkSwitcherSidebarHeader(model: model, productsOnly: false)
            }
            switch value.presentation {
            case .list:
                WorkNavigatorList(model: model, focus: focus).equatable()
            case .loading:
                ProgressView()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            case .empty:
                Color.clear
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }
}

/// The work navigator: search field plus collapsible status sections.
struct WorkNavigatorList: View, @MainActor Equatable {
    let model: ChatViewModel
    let focus: FocusState<NavigatorFocus?>.Binding
    @StateObject private var state: WorkPresentationValue<NavigatorChromeValue>
    // Not read by this view. Reading the environment value changes how SwiftUI
    // diffs the navigator rows; removing it makes row comparisons on a select
    // exceed the `chromeComparison` budget enforced in NavigatorPerformanceTests.
    @Environment(\.openWindow) private var openWindow

    init(model: ChatViewModel, focus: FocusState<NavigatorFocus?>.Binding) {
        self.model = model
        self.focus = focus
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            NavigatorChromeValue(model: model)
        })
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.model === rhs.model }

    var body: some View {
        NavigatorWorkCounters.shared.record(.navigatorBody)
        let value = state.value
        return Group {
            // The pane explains the incompatibility; there is nothing to list.
            if value.compatibilityMessage == nil {
                navigator(value)
            } else {
                Color.clear
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .environmentObject(model)
    }

    // Bindings and actions below capture ids and scalars, never `value` or a
    // row: SwiftUI compares what a closure captured on every transaction.
    private func navigator(_ value: NavigatorChromeValue) -> some View {
        let scope = value.scopeKey
        let sections = value.sections
        let searchText = value.searchText
        return VStack(spacing: 8) {
            HStack(spacing: 6) {
                TextField("Search tasks and revision asks", text: Binding(
                    get: { searchText }, set: { model.workSearchText = $0 }))
                    .textFieldStyle(.roundedBorder)
                // The project list is not on screen in navigator mode, so keep a
                // one-click route to the selected project's information.
                if value.isConnected && model.selectedProject != nil {
                    Button { WorkSwitcherSelection.projectInfo.apply(to: model) } label: {
                        Image(systemName: "info.circle")
                    }
                    .buttonStyle(.borderless)
                    .help("Project information")
                    .accessibilityLabel("Project information")
                }
            }
            .padding(.horizontal, 8)
            if !value.attentionItems.isEmpty {
                ExternalTrackerSyncBanner(items: value.attentionItems)
                    .padding(.horizontal, 8)
            }
            GeometryReader { geometry in
                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: SidebarRowStyle.rowSpacing) {
                            ForEach(sections) { section in
                                sectionHeader(section, value: value)
                                if !value.collapsed.contains(section.section) {
                                    if section.rows.isEmpty && !(section.section == .landed && value.historyPaging != nil) {
                                        Text("No tasks").font(.caption).foregroundStyle(.secondary).padding(8)
                                    }
                                    ForEach(section.rows) { row in
                                        let rowID = row.id
                                        let askID = row.matchingAskID
                                        // Keep tap, keyboard and focus modifiers inside
                                        // WorkNavigatorObservedRow so nested red status icon
                                        // buttons keep their own click/popover targets without
                                        // extra outer NavigatorRow comparisons during list updates.
                                        WorkNavigatorObservedRow(row: row,
                                            project: value.projectNames[row.id],
                                            width: geometry.size.width,
                                            isSelected: value.selectedRootID == row.id,
                                            model: model,
                                            focus: focus) {
                                                model.selectWorkCard(rowID)
                                                model.selectNavigatorRoot(rowID, askID: askID)
                                                focus.wrappedValue = .row(rowID)
                                            }
                                        .equatable()
                                        .id(rowID)
                                    }
                                    if section.section == .landed, let paging = value.historyPaging {
                                        DoneHistoryPagingControls(value: paging, model: model)
                                    }
                                }
                            }
                        }
                        .scrollTargetLayout().padding(.horizontal, 4)
                    }
                    .modifier(WorkNavigatorScrollPosition(model: model, scope: scope))
                    .onAppear {
                        if let id = model.navigatorRevealRootID ?? model.navigator.pendingRevealScrollID {
                            model.navigator.pendingRevealScrollID = nil
                            focus.wrappedValue = .row(id)
                            proxy.scrollTo(id)
                            model.confirmNavigatorReveal(rootID: id)
                        }
                    }
                    .onChange(of: value.revealGeneration) { _, _ in
                        if let id = model.navigator.selectedRootID {
                            model.navigator.pendingRevealScrollID = nil
                            focus.wrappedValue = .row(id)
                            proxy.scrollTo(id)
                            model.confirmNavigatorReveal(rootID: id)
                        }
                    }
                    .onKeyPress(keys: [.upArrow, .downArrow, .home, .end, .leftArrow, .rightArrow, .return]) { press in
                        handleKey(press.key)
                    }
                }
            }
            .id(scope)
        }
        .padding(.top, 2)
        .padding(.bottom, 8)
    }

    private func sectionHeader(_ section: NavigatorSectionRows, value: NavigatorChromeValue) -> some View {
        let kind = section.section
        let expanded = !value.collapsed.contains(kind)
        let unloaded = kind == .landed && value.historyPaging?.loaded == false
        // Paged history holds one page, so its row count is not a total.
        let paged = kind == .landed && value.historyPaging != nil
        let counts = unloaded ? "Not loaded" : paged ? "\(section.rows.count) shown"
            : value.isSearchActive ? "\(section.rows.count) / \(section.total)" : "\(section.total)"
        let spokenCounts = unloaded ? "history not loaded" : paged ? "\(section.rows.count) shown on this page"
            : "\(section.rows.count) shown of \(section.total)"
        return FullRowDisclosureHeader(isExpanded: Binding(
            get: { expanded },
            set: { model.setNavigatorSection(kind, expanded: $0); focus.wrappedValue = .section(kind) }
        )) {
            HStack {
                SidebarSectionTitle(section.section.title)
                Spacer()
                Text(counts)
                    .font(.caption).monospacedDigit().foregroundStyle(.secondary)
            }
            .padding(.horizontal, 8).padding(.vertical, 6).contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .focusable()
        .focused(focus, equals: .section(section.section))
        .accessibilityLabel("\(section.section.title), \(spokenCounts), \(expanded ? "expanded" : "collapsed")")
    }

    private func handleKey(_ key: KeyEquivalent) -> KeyPress.Result {
        guard let current = focus.wrappedValue, current != .detail else { return .ignored }
        if key == .return { focus.wrappedValue = .detail; return .handled }
        if key == .leftArrow || key == .rightArrow {
            let section: NavigatorSection?
            if case .section(let value) = current { section = value }
            else { section = model.navigatorSelectedTask.map { model.navigatorSection(for: $0) } }
            guard let section else { return .ignored }
            focus.wrappedValue = .section(section)
            model.setNavigatorSection(section, expanded: key == .rightArrow)
        } else {
            model.moveNavigatorSelection(by: key == .upArrow || key == .home ? -1 : 1,
                                         edge: key == .home || key == .end)
            if let id = model.navigator.selectedRootID { focus.wrappedValue = .row(id) }
        }
        return .handled
    }
}
