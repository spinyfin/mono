import SwiftUI

struct WorkSidebarView: View, @MainActor Equatable {
    let model: ChatViewModel
    @StateObject private var state: WorkPresentationValue<WorkSidebarSnapshot>

    init(model: ChatViewModel) {
        self.model = model
        _state = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            WorkSidebarSnapshot(model: model)
        })
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.model === rhs.model }

    var body: some View {
        let value = state.value
        List {
            if !value.products.isEmpty {
                Section {
                    ZStack(alignment: .trailing) {
                        SidebarProductPicker(
                            selection: workProductSelection,
                            products: value.products
                        )
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.trailing, 56)

                        HStack(spacing: 4) {
                            if value.editorialControlsEnabled {
                                Button {
                                    if let productID = model.selectedProduct?.id {
                                        model.openEditorialControls(productID: productID)
                                    }
                                } label: {
                                    Image(systemName: "doc.text.magnifyingglass")
                                        .frame(width: 16, height: 16)
                                }
                                .buttonStyle(.borderless)
                                .help("Editorial Rules")
                                .disabled(value.selectedProduct == nil || !value.isConnected)
                            }

                            Button {
                                model.presentEditSelectedProduct()
                            } label: {
                                Image(systemName: "square.and.pencil")
                                    .frame(width: 16, height: 16)
                            }
                            .buttonStyle(.borderless)
                            .padding(.trailing, -2)
                            .help("Edit Product")
                            .disabled(value.selectedProduct == nil || !value.isConnected)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .listRowInsets(EdgeInsets(top: 3, leading: -8, bottom: 3, trailing: 0))

                    let attentionItems = value.attentionItems
                    if !attentionItems.isEmpty {
                        ExternalTrackerSyncBanner(items: attentionItems)
                            .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    SidebarSectionTitle("Product")
                }
            }

            if value.selectedProduct != nil {
                Section {
                    WorkSidebarFilterRow(
                        title: "All Projects",
                        subtitle: nil,
                        systemImage: "square.stack.3d.up",
                        isSelected: !value.hasProjectFilters,
                        trailing: nil,
                        showsCheckbox: false
                    )
                    .listRowInsets(SidebarRowStyle.rowInsets)
                    .listRowBackground(Color.clear)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        model.clearProjectFilters()
                    }

                    let choresUnblocked = value.counts.products[value.selectedProduct?.id ?? "", default: .init()].unblocked
                    let choresBlocked = value.counts.products[value.selectedProduct?.id ?? "", default: .init()].blocked
                    WorkSidebarFilterRow(
                        title: "No Project",
                        subtitle: nil,
                        systemImage: "tray",
                        isSelected: value.choresOnly,
                        trailing: nil,
                        showsCheckbox: false,
                        unblockedCount: choresUnblocked > 0 ? choresUnblocked : nil,
                        blockedCount: choresBlocked > 0 ? choresBlocked : nil
                    )
                    .listRowInsets(SidebarRowStyle.rowInsets)
                    .listRowBackground(Color.clear)
                    .contentShape(Rectangle())
                    .onTapGesture {
                        model.setFilterToChoresOnly(!model.filterToChoresOnly)
                    }

                    ForEach(value.projects) { project in
                        let isOn = value.selectedProjectIDs.contains(project.id)
                        let isArchived = project.status == "archived"
                        let isArchiving = value.archivingProjectIDs.contains(project.id)
                        let isParked = project.isParked
                        let parkedCount = value.counts.projects[project.id, default: .init()].parked
                        let unblocked = value.counts.projects[project.id, default: .init()].unblocked
                        let blocked = value.counts.projects[project.id, default: .init()].blocked
                        let docPresentation = ProjectDesignDocAffordancePresentation.from(
                            project: project
                        )
                        WorkSidebarFilterRow(
                            title: project.name,
                            subtitle: isArchiving ? "Archiving…" : project.sidebarSubtitle(parkedItemCount: parkedCount),
                            systemImage: project.sidebarSystemImage,
                            isSelected: isOn,
                            trailing: nil,
                            showsCheckbox: true,
                            isCheckboxOn: isOn,
                            dimmed: isArchived || isArchiving || isParked,
                            unblockedCount: unblocked > 0 ? unblocked : nil,
                            blockedCount: blocked > 0 ? blocked : nil,
                            designDocPresentation: docPresentation,
                            onOpenDesignDoc: docPresentation != nil ? { model.openProjectDesignDoc(project) } : nil
                        )
                        .listRowInsets(SidebarRowStyle.rowInsets)
                        .listRowBackground(Color.clear)
                        .contentShape(Rectangle())
                        .onTapGesture {
                            model.toggleProjectFilter(project.id)
                        }
                        .contextMenu {
                            if isParked {
                                Button("Unpark") {
                                    model.unpark(id: project.id)
                                }
                            } else if !isArchived && project.status != "done" {
                                Button("Park…") {
                                    model.requestPark(project: project)
                                }
                            }
                            if !isArchived {
                                Button("Archive") {
                                    model.archiveProject(id: project.id)
                                }
                                .disabled(isArchiving)
                            }
                        }
                    }
                } header: {
                    SidebarSectionTitle("Projects")
                }

                Section {
                    Toggle("Include chores", isOn: Binding(
                        get: { model.includeChores },
                        set: { model.setIncludeChores($0) }
                    ))
                    .listRowInsets(EdgeInsets(top: 4, leading: 8, bottom: 4, trailing: 8))
                    .listRowBackground(Color.clear)

                    Toggle("Show blocked only", isOn: Binding(
                        get: { model.showBlockedOnly },
                        set: { model.setShowBlockedOnly($0) }
                    ))
                    .listRowInsets(EdgeInsets(top: 4, leading: 8, bottom: 4, trailing: 8))
                    .listRowBackground(Color.clear)

                    Toggle("Show parked", isOn: Binding(
                        get: { model.showParked },
                        set: { model.setShowParked($0) }
                    ))
                    .help("Add parked tasks and projects' tasks back to the board. Un-parked work is never hidden by this.")
                    .listRowInsets(EdgeInsets(top: 4, leading: 8, bottom: 4, trailing: 8))
                    .listRowBackground(Color.clear)

                    Toggle("Show archived projects", isOn: Binding(
                        get: { model.showArchivedProjects },
                        set: { model.setShowArchivedProjects($0) }
                    ))
                    .listRowInsets(EdgeInsets(top: 4, leading: 8, bottom: 4, trailing: 8))
                    .listRowBackground(Color.clear)
                } header: {
                    SidebarSectionTitle("Options")
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom) {
            HStack {
                Spacer()
                if !value.isConnected {
                    Label("Disconnected", systemImage: "circle.fill")
                        .foregroundStyle(.red)
                        .font(.caption)
                }
            }
            .padding(.horizontal, 12)
            .padding(.top, 8)
        }
    }

    private var workProductSelection: Binding<String?> {
        Binding(
            get: {
                model.selectedProduct?.id ?? model.activeProducts.first?.id
            },
            set: { newValue in
                guard let productID = newValue else { return }
                model.selectWorkProduct(productID)
            }
        )
    }
}

/// Section header styling for whatever occupies the Work sidebar column.
struct SidebarSectionTitle: View {
    let title: String

    init(_ title: String) { self.title = title }

    var body: some View {
        Text(title)
            .font(.caption.weight(.semibold))
            .foregroundStyle(.secondary)
            .textCase(.uppercase)
    }
}

/// Shared metrics, typography and selection styling for rows in the Work
/// sidebar column (`WorkSidebarFilterRow` and `WorkNavigatorRow`).
enum SidebarRowStyle {
    static let rowInsets = EdgeInsets(top: 3, leading: 8, bottom: 3, trailing: 8)
    /// Padding a row applies around its own content, inside `rowInsets`.
    static let contentPadding = EdgeInsets(top: 6, leading: 8, bottom: 6, trailing: 4)
    /// Height of a single-line row's content (its title beside the icon).
    static let contentHeight: CGFloat = 17
    static let accessibilityMinHeight: CGFloat = 52
    static let rowSpacing: CGFloat = 0
    static let iconSize: CGFloat = 14
    static let iconWeight: Font.Weight = .medium
    static let iconWidth: CGFloat = 15

    static func titleWeight(isSelected: Bool) -> Font.Weight {
        isSelected ? .semibold : .regular
    }

    static func titleFont(isSelected: Bool, isAccessibilitySize: Bool = false) -> Font {
        isAccessibilitySize
            ? .system(size: 17, weight: titleWeight(isSelected: isSelected))
            : .body.weight(titleWeight(isSelected: isSelected))
    }

    static func iconStyle(isSelected: Bool, dimmed: Bool = false) -> HierarchicalShapeStyle {
        (isSelected && !dimmed) ? .primary : .secondary
    }
}

/// Leading icon styled identically across sidebar row types.
struct SidebarRowIcon: View {
    let systemName: String
    let isSelected: Bool
    var dimmed: Bool = false

    var body: some View {
        Image(systemName: systemName)
            .foregroundStyle(SidebarRowStyle.iconStyle(isSelected: isSelected, dimmed: dimmed))
            .font(.system(size: SidebarRowStyle.iconSize, weight: SidebarRowStyle.iconWeight))
            .frame(width: SidebarRowStyle.iconWidth, alignment: .center)
    }
}

extension View {
    /// Gives a row outside a sidebar `List` the padding and height a
    /// single-line project row has inside one. The standard height is fixed so
    /// that taller trailing symbols draw into the padding instead of growing the
    /// row; accessibility sizes grow with their content.
    func sidebarRowFrame(isAccessibilitySize: Bool = false) -> some View {
        let padding = SidebarRowStyle.contentPadding
        return frame(height: isAccessibilitySize ? nil : SidebarRowStyle.contentHeight)
            .padding(.leading, padding.leading)
            .padding(.trailing, padding.trailing)
            .padding(.vertical, isAccessibilitySize ? 0 : padding.top)
            .padding(SidebarRowStyle.rowInsets)
            .frame(
                maxWidth: .infinity,
                minHeight: isAccessibilitySize ? SidebarRowStyle.accessibilityMinHeight : nil,
                alignment: .leading
            )
    }
}
