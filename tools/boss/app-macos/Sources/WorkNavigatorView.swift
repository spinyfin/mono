import SwiftUI

enum NavigatorFocus: Hashable {
    case row(String), section(NavigatorSection), detail
}

struct WorkNavigatorView: View, @MainActor Equatable {
    let model: ChatViewModel
    var workspace: WorkersWorkspaceModel? = nil
    @StateObject private var state: WorkPresentationValue<NavigatorChromeValue>
    let registry: NavigatorDetailRegistry
    @Environment(\.openWindow) private var openWindow
    @FocusState private var focus: NavigatorFocus?

    init(model: ChatViewModel, workspace: WorkersWorkspaceModel? = nil, registry: NavigatorDetailRegistry? = nil) {
        self.model = model
        self.workspace = workspace
        self.registry = registry ?? .navigator(workspace: workspace)
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            NavigatorChromeValue(model: model)
        })
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.model === rhs.model && lhs.workspace === rhs.workspace }

    var body: some View {
        NavigatorWorkCounters.shared.record(.navigatorBody)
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
                HSplitView {
                    navigator(value).frame(minWidth: 260, idealWidth: 360, maxWidth: 520)
                    WorkNavigatorDetail(model: model, registry: registry)
                        .equatable()
                        .frame(minWidth: 280, maxWidth: .infinity, maxHeight: .infinity)
                        .focusable().focused($focus, equals: .detail)
                        .onKeyPress(.escape) {
                            guard let id = model.navigator.selectedRootID else { return .ignored }
                            if model.navigatorVisibleRows.contains(where: { $0.id == id }) {
                                focus = .row(id)
                            } else if let root = model.navigatorSelectedTask?.navigator?.root {
                                focus = .section(root.displaySection)
                            }
                            return .handled
                        }
                }
            }
        }
        .background(Color(nsColor: .windowBackgroundColor))
        .environmentObject(model)
    }

    // Bindings and actions below capture ids and scalars, never `value` or a
    // row: SwiftUI compares what a closure captured on every transaction.
    private func navigator(_ value: NavigatorChromeValue) -> some View {
        let scope = value.scopeKey
        let sections = value.sections
        let searchText = value.searchText
        return VStack(spacing: 8) {
            scopePicker(value)
            TextField("Search tasks and revision asks", text: Binding(
                get: { searchText }, set: { model.workSearchText = $0 }))
                .textFieldStyle(.roundedBorder).padding(.horizontal, 8)
            GeometryReader { geometry in
                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 2) {
                            ForEach(sections) { section in
                                sectionHeader(section, value: value)
                                if !value.collapsed.contains(section.section) {
                                    if section.rows.isEmpty {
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
                                            focus: $focus) {
                                                model.selectWorkCard(rowID)
                                                model.selectNavigatorRoot(rowID, askID: askID)
                                                focus = .row(rowID)
                                            }
                                        .equatable()
                                        .id(rowID)
                                    }
                                }
                            }
                        }
                        .scrollTargetLayout().padding(.horizontal, 4)
                    }
                    .modifier(WorkNavigatorScrollPosition(model: model, scope: scope))
                    .onAppear {
                        if let id = model.navigatorRevealRootID {
                            proxy.scrollTo(id)
                            model.confirmNavigatorReveal(rootID: id)
                        }
                    }
                    .onChange(of: value.revealGeneration) { _, _ in
                        if let id = model.navigator.selectedRootID {
                            focus = .row(id)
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
        .padding(.vertical, 8)
    }

    private func scopePicker(_ value: NavigatorChromeValue) -> some View {
        let selection = value.scopeSelection
        return HStack {
            Picker("Scope", selection: Binding(
                get: { selection },
                set: { id in
                    guard id != "multiple" else { return }
                    model.changeNavigatorScope {
                        model.selectedProjectFilterIDs = id.isEmpty || id == "unprojected" ? [] : [id]
                        model.filterToChoresOnly = id == "unprojected"
                        model.defaults.set(model.filterToChoresOnly, forKey: model.filterToChoresOnlyDefaultsKey)
                        model.persistProjectFilterIDs()
                    }
                }
            )) {
                Text(value.selectedProductName ?? "All projects").tag("")
                Text("No project").tag("unprojected")
                if value.visibleProjectCount > 1 {
                    Text("\(value.visibleProjectCount) projects").tag("multiple")
                }
                ForEach(value.projects) { project in Text(project.name).tag(project.id) }
            }
            .labelsHidden()
            if let projectID = value.selectedProject?.id {
                Button {
                    guard let project = model.project(withID: projectID) else { return }
                    model.pendingWorkEditRequest = WorkEditRequest(item: .project(project))
                } label: { Image(systemName: "info.circle") }
                    .help("Project information").disabled(!value.isConnected)
            }
            if value.projectAttentionCount > 0 {
                Button { openWindow(id: "attentions") } label: {
                    Label("\(value.projectAttentionCount)", systemImage: "bell.badge")
                }
                .help("Open project notifications")
                .accessibilityLabel("\(value.projectAttentionCount) project notifications")
            }
        }
        .padding(.horizontal, 8)
    }

    private func sectionHeader(_ section: NavigatorSectionRows, value: NavigatorChromeValue) -> some View {
        let kind = section.section
        let expanded = !value.collapsed.contains(kind)
        return Button {
            model.setNavigatorSection(kind, expanded: !expanded)
            focus = .section(kind)
        } label: {
            HStack {
                Image(systemName: expanded ? "chevron.down" : "chevron.right").frame(width: 12)
                Text(section.section.title).fontWeight(.semibold)
                Spacer()
                Text(value.isSearchActive ? "\(section.rows.count) / \(section.total)" : "\(section.total)")
                    .monospacedDigit().foregroundStyle(.secondary)
            }
            .padding(8).contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .focusable()
        .focused($focus, equals: .section(section.section))
        .accessibilityLabel("\(section.section.title), \(section.rows.count) shown of \(section.total), \(expanded ? "expanded" : "collapsed")")
    }

    private func handleKey(_ key: KeyEquivalent) -> KeyPress.Result {
        guard let focus, focus != .detail else { return .ignored }
        if key == .return { self.focus = .detail; return .handled }
        if key == .leftArrow || key == .rightArrow {
            let section: NavigatorSection?
            if case .section(let value) = focus { section = value }
            else { section = model.navigatorSelectedTask?.navigator?.root?.displaySection }
            guard let section else { return .ignored }
            self.focus = .section(section)
            model.setNavigatorSection(section, expanded: key == .rightArrow)
        } else {
            model.moveNavigatorSelection(by: key == .upArrow || key == .home ? -1 : 1,
                                         edge: key == .home || key == .end)
            if let id = model.navigator.selectedRootID { self.focus = .row(id) }
        }
        return .handled
    }
}
