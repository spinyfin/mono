import AppKit
import SwiftUI

/// Where the shared product/project switcher is drawn. Toolbar keeps the
/// compact bordered control; sidebar fills the column and looks like a menu.
enum WorkSwitcherChrome: Equatable {
    case toolbar
    case sidebar
}

/// Which surface hosts the Work switcher for the current window state.
enum WorkSwitcherPlacement: Equatable {
    /// Compact control in the toolbar next to the sidebar toggle (sidebar hidden).
    case toolbar
    /// Full-width header row pinned at the top of the sidebar column (windowed or zoomed).
    case sidebar
    /// Full-width header row in the empty toolbar strip above the sidebar (full screen).
    case sidebarToolbar
}

struct WorkSwitcherToolbar: View {
    let model: ChatViewModel
    var productsOnly: Bool
    var chrome: WorkSwitcherChrome
    var openAttentions: (() -> Void)? = nil
    @StateObject private var label: WorkPresentationValue<String>
    @State private var isPresented = false
    @Environment(\.isEnabled) private var isEnabled

    init(
        model: ChatViewModel,
        productsOnly: Bool = false,
        chrome: WorkSwitcherChrome = .toolbar,
        openAttentions: (() -> Void)? = nil
    ) {
        self.model = model
        self.productsOnly = productsOnly
        self.chrome = chrome
        self.openAttentions = openAttentions
        _label = StateObject(wrappedValue: WorkPresentationValue(updates: model.presentationUpdates) {
            productsOnly ? model.workProductSwitcherLabel : model.workSwitcherLabel
        })
    }

    /// Resolves where the Work switcher belongs. Only native full screen moves
    /// the picker into the empty toolbar strip above the sidebar; zoomed
    /// windows still display the traffic-light buttons in that strip, so they
    /// keep the picker in the sidebar.
    static func placement(
        navigationMode: NavigationMode,
        isWorkSidebarHidden: Bool,
        isWindowFullScreen: Bool
    ) -> WorkSwitcherPlacement? {
        guard navigationMode == .work else { return nil }
        if isWorkSidebarHidden { return .toolbar }
        return isWindowFullScreen ? .sidebarToolbar : .sidebar
    }

    /// Keep the picker in the sidebar until the titlebar host reports a
    /// usable frame, so a failed full-screen install cannot hide it.
    static func resolvedPlacement(
        planned: WorkSwitcherPlacement?,
        titlebarMounted: Bool
    ) -> WorkSwitcherPlacement? {
        if planned == .sidebarToolbar && !titlebarMounted {
            return .sidebar
        }
        return planned
    }

    static func isVisible(model: ChatViewModel) -> Bool {
        // The same switcher sits at the top of the Work sidebar (or the empty
        // toolbar strip above it in full screen) when that column is showing.
        // The toolbar copy is for Work with the sidebar hidden.
        placement(
            navigationMode: model.navigationMode,
            isWorkSidebarHidden: model.isWorkSidebarHidden,
            isWindowFullScreen: false
        ) == .toolbar
    }

    static func selectProductInstruction(placement: WorkSwitcherPlacement?) -> String {
        switch placement {
        case .toolbar:
            "Choose a product from the switcher in the toolbar."
        case .sidebarToolbar:
            "Choose a product from the switcher above the sidebar."
        case .sidebar, nil:
            "Choose a product from the switcher in the sidebar."
        }
    }

    var body: some View {
        Group {
            if chrome == .sidebar {
                Button(action: toggle) { sidebarLabel }
                    .buttonStyle(.plain)
            } else {
                Button(action: toggle) { toolbarLabel }
            }
        }
        .keyboardShortcut("p", modifiers: [.command, .shift])
        .help(helpText)
        .accessibilityLabel("\(helpPrefix): \(label.value)")
        .accessibilityIdentifier("work.recentSwitcher")
        .popover(isPresented: $isPresented, arrowEdge: .bottom) {
            WorkSwitcherMenu(model: model, productsOnly: productsOnly, openAttentions: openAttentions) {
                isPresented = false
            }
        }
        .onChange(of: isEnabled) { _, enabled in
            if !enabled { isPresented = false }
        }
    }

    private var helpPrefix: String {
        productsOnly ? "Switch product" : "Switch product or project"
    }

    private var helpText: String { "\(helpPrefix) (⌘⇧P)" }

    private func toggle() {
        guard isEnabled else { return }
        isPresented.toggle()
    }

    private var toolbarLabel: some View {
        HStack(spacing: 5) {
            Text(label.value).lineLimit(1).truncationMode(.middle)
            Image(systemName: "chevron.down").font(.caption2)
        }
        .frame(maxWidth: 240)
    }

    private var sidebarLabel: some View {
        HStack(spacing: 5) {
            Text(label.value).lineLimit(1).truncationMode(.middle)
            Spacer(minLength: 0)
            Image(systemName: "chevron.up.chevron.down")
                .font(.caption2)
                .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.45), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
    }
}

/// Pinned header used at the top of the Navigator and Kanban sidebars.
struct WorkSwitcherSidebarHeader: View {
    let model: ChatViewModel
    var productsOnly: Bool
    var showsProductActions: Bool = false
    var editorialControlsEnabled: Bool = false
    var isConnected: Bool = false
    var hasSelectedProduct: Bool = false
    var openAttentions: (() -> Void)? = nil

    var body: some View {
        HStack(alignment: .center, spacing: 4) {
            WorkSwitcherToolbar(
                model: model,
                productsOnly: productsOnly,
                chrome: .sidebar,
                openAttentions: openAttentions
            )
            .id(productsOnly)
            if showsProductActions {
                if editorialControlsEnabled {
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
                    .disabled(!hasSelectedProduct || !isConnected)
                }
                Button {
                    model.presentEditSelectedProduct()
                } label: {
                    Image(systemName: "square.and.pencil")
                        .frame(width: 16, height: 16)
                }
                .buttonStyle(.borderless)
                .help("Edit Product")
                .disabled(!hasSelectedProduct || !isConnected)
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
    }
}

/// Both mouse and keyboard activation call the sidebar's existing commands.
enum WorkSwitcherSelection: Hashable {
    case product(String)
    case editProduct
    case editorialRules
    case allProjects
    case noProject
    case project(String)
    case projectInfo
    case projectDesignDoc
    case unparkProject
    case parkProject
    case archiveProject
    case projectNotifications
    case toggleParked
    case toggleArchivedProjects

    /// `openAttentions` opens the global notifications window, which only the
    /// calling view can do (it owns the `openWindow` action).
    @MainActor func apply(to model: ChatViewModel, openAttentions: () -> Void = {}) {
        switch self {
        case .product(let id): model.selectWorkProduct(id)
        case .editProduct: model.presentEditSelectedProduct()
        case .editorialRules:
            if let productID = model.selectedProduct?.id { model.openEditorialControls(productID: productID) }
        case .allProjects: model.clearProjectFilters()
        case .noProject: model.setFilterToChoresOnly(true)
        case .projectInfo:
            if let project = model.selectedProject { model.pendingWorkEditRequest = WorkEditRequest(item: .project(project)) }
        case .projectDesignDoc:
            if let project = model.selectedProject { model.openProjectDesignDoc(project) }
        case .unparkProject:
            if let project = model.selectedProject { model.unpark(id: project.id) }
        case .parkProject:
            if let project = model.selectedProject { model.requestPark(project: project) }
        case .archiveProject:
            if let project = model.selectedProject { model.archiveProject(id: project.id) }
        case .projectNotifications: openAttentions()
        case .project(let id): model.toggleProjectFilter(id)
        case .toggleParked: model.setShowParked(!model.showParked)
        case .toggleArchivedProjects: model.setShowArchivedProjects(!model.showArchivedProjects)
        }
    }
}

struct WorkSwitcherMenu: View {
    @ObservedObject var model: ChatViewModel
    var productsOnly: Bool = false
    var openAttentions: (() -> Void)? = nil
    var dismiss: () -> Void
    @State private var highlighted: WorkSwitcherSelection?
    @Environment(\.openWindow) private var openWindow

    private var hasEditProduct: Bool { Self.showsEditProduct(model) }
    private var hasEditorialRules: Bool { Self.showsEditorialRules(model) }
    private var hasProjectInfo: Bool { Self.showsProjectInfo(model) }
    private var hasProjectDesignDoc: Bool { Self.showsProjectDesignDoc(model) }
    private var hasUnparkProject: Bool { Self.showsUnparkProject(model) }
    private var hasParkProject: Bool { Self.showsParkProject(model) }
    private var hasArchiveProject: Bool { Self.showsArchiveProject(model) }
    private var attentionCount: Int { model.navigatorProjectAttentionCount }

    static func showsEditProduct(_ model: ChatViewModel) -> Bool {
        model.isConnected && model.selectedProduct != nil
    }

    static func showsEditorialRules(_ model: ChatViewModel) -> Bool {
        model.isConnected && model.selectedProduct != nil && model.isEditorialControlsEnabled
    }

    /// Project information needs exactly one selected project and a live connection.
    static func showsProjectInfo(_ model: ChatViewModel) -> Bool {
        model.isConnected && model.selectedProject != nil
    }

    static func showsProjectDesignDoc(_ model: ChatViewModel) -> Bool {
        model.selectedProject.flatMap { ProjectDesignDocAffordancePresentation.from(project: $0) } != nil
    }

    static func showsUnparkProject(_ model: ChatViewModel) -> Bool {
        model.isConnected && (model.selectedProject?.isParked ?? false)
    }

    static func showsParkProject(_ model: ChatViewModel) -> Bool {
        guard model.isConnected, let project = model.selectedProject else { return false }
        return !project.isParked && project.status != "archived" && project.status != "done"
    }

    static func showsArchiveProject(_ model: ChatViewModel) -> Bool {
        guard model.isConnected, let project = model.selectedProject else { return false }
        return project.status != "archived" && !model.archivingProjectIDs.contains(project.id)
    }

    private var choices: [WorkSwitcherSelection] { Self.choices(for: model, productsOnly: productsOnly) }

    static func choices(for model: ChatViewModel, productsOnly: Bool = false) -> [WorkSwitcherSelection] {
        let products = model.recentWorkProducts.map { WorkSwitcherSelection.product($0.id) }
            + model.moreWorkProducts.map { .product($0.id) }
        let productActions: [WorkSwitcherSelection] =
            (showsEditProduct(model) ? [.editProduct] : [])
            + (showsEditorialRules(model) ? [.editorialRules] : [])
        if productsOnly {
            return products + productActions
        }
        return products
            + (model.selectedProduct == nil ? [] : [.allProjects, .noProject] + model.recentWorkProjects.map { .project($0.id) }
                + model.moreWorkProjects.map { .project($0.id) }
                + productActions
                + (showsProjectInfo(model) ? [.projectInfo] : [])
                + (showsProjectDesignDoc(model) ? [.projectDesignDoc] : [])
                + (showsUnparkProject(model) ? [.unparkProject] : [])
                + (showsParkProject(model) ? [.parkProject] : [])
                + (showsArchiveProject(model) ? [.archiveProject] : [])
                + (model.navigatorProjectAttentionCount > 0 ? [.projectNotifications] : [])
                + [.toggleParked, .toggleArchivedProjects])
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView { content }
                .frame(maxHeight: Self.maxMenuHeight)
                .onChange(of: highlighted) { _, choice in
                    if let choice { proxy.scrollTo(choice) }
                }
        }
        .padding(8)
        .frame(width: 300)
        .onAppear { highlighted = choices.first }
        .background(WorkSwitcherKeyboard { code in
            switch code {
            case 125: move(1)
            case 126: move(-1)
            case 36, 76:
                if let highlighted, choices.contains(highlighted) { activate(highlighted) }
            case 53: dismiss()
            default: return false
            }
            return true
        }.frame(width: 0, height: 0))
        .onChange(of: choices) { _, updated in
            if let highlighted, !updated.contains(highlighted) { self.highlighted = updated.first }
        }
    }

    /// Caps the menu so many selected projects scroll instead of overflowing the display.
    static let maxMenuHeight: CGFloat = 420

    private var content: some View {
        VStack(alignment: .leading, spacing: 3) {
            heading("Recent products")
            ForEach(model.recentWorkProducts) { product in
                row(product.name, choice: .product(product.id), selected: model.selectedWorkProductID == product.id)
            }
            if !model.moreWorkProducts.isEmpty {
                heading("More products")
                ForEach(model.moreWorkProducts) { product in
                    row(product.name, choice: .product(product.id), selected: model.selectedWorkProductID == product.id)
                }
            }
            if model.recentWorkProducts.isEmpty {
                Text("No active products").foregroundStyle(.secondary).padding(8)
            }
            if productsOnly {
                if hasEditProduct || hasEditorialRules {
                    Divider().padding(.vertical, 5)
                    if hasEditProduct {
                        row("Edit product", choice: .editProduct, selected: false)
                    }
                    if hasEditorialRules {
                        row("Editorial rules", choice: .editorialRules, selected: false)
                    }
                }
            } else if model.selectedProduct != nil {
                Divider().padding(.vertical, 5)
                heading("Recent projects")
                row("All projects", choice: .allProjects, selected: !model.hasProjectFilters)
                row("No project", choice: .noProject, selected: model.filterToChoresOnly)
                ForEach(model.recentWorkProjects) { project in
                    projectRow(project)
                }
                if !model.moreWorkProjects.isEmpty {
                    heading("More projects")
                    ForEach(model.moreWorkProjects) { project in
                        projectRow(project)
                    }
                }
                Divider().padding(.vertical, 5)
                if hasEditProduct {
                    row("Edit product", choice: .editProduct, selected: false)
                }
                if hasEditorialRules {
                    row("Editorial rules", choice: .editorialRules, selected: false)
                }
                if hasProjectInfo {
                    row("Project information", choice: .projectInfo, selected: false)
                }
                if hasProjectDesignDoc {
                    row("Open design doc", choice: .projectDesignDoc, selected: false)
                }
                if hasUnparkProject {
                    row("Unpark project", choice: .unparkProject, selected: false)
                }
                if hasParkProject {
                    row("Park project…", choice: .parkProject, selected: false)
                }
                if hasArchiveProject {
                    row("Archive project", choice: .archiveProject, selected: false)
                }
                if attentionCount > 0 {
                    row("Project notifications (\(attentionCount))", choice: .projectNotifications, selected: false)
                }
                row("Show parked", choice: .toggleParked, selected: model.showParked)
                row("Show archived projects", choice: .toggleArchivedProjects, selected: model.showArchivedProjects)
            }
        }
    }

    private func projectRow(_ project: WorkProject) -> some View {
        let isArchived = project.status == "archived"
        let isArchiving = model.archivingProjectIDs.contains(project.id)
        let hasDesignDoc = ProjectDesignDocAffordancePresentation.from(project: project) != nil
        return row(project.name, choice: .project(project.id), selected: model.selectedProjectFilterIDs.contains(project.id))
            .contextMenu {
                if hasDesignDoc {
                    Button("Open Design Doc") {
                        model.openProjectDesignDoc(project)
                        dismiss()
                    }
                }
                if project.isParked {
                    Button("Unpark") {
                        model.unpark(id: project.id)
                        dismiss()
                    }
                } else if !isArchived && project.status != "done" {
                    Button("Park…") {
                        model.requestPark(project: project)
                        dismiss()
                    }
                }
                if !isArchived {
                    Button("Archive") {
                        model.archiveProject(id: project.id)
                        dismiss()
                    }
                    .disabled(isArchiving)
                }
            }
    }

    private func heading(_ title: String) -> some View {
        Text(title).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            .padding(.horizontal, 8).padding(.vertical, 4)
    }

    private func row(_ title: String, choice: WorkSwitcherSelection, selected: Bool) -> some View {
        Button { activate(choice) } label: {
            HStack(spacing: 8) {
                Image(systemName: "checkmark").opacity(selected ? 1 : 0).frame(width: 12)
                Text(title).lineLimit(2).multilineTextAlignment(.leading)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 8).padding(.vertical, 6)
            .contentShape(Rectangle())
            .background(highlighted == choice ? Color.accentColor.opacity(0.18) : Color.clear,
                        in: RoundedRectangle(cornerRadius: 5))
        }
        .buttonStyle(.plain)
        .id(choice)
        .accessibilityAddTraits(selected ? .isSelected : [])
        .onHover { if $0 { highlighted = choice } }
    }

    private func move(_ step: Int) {
        guard !choices.isEmpty else { return }
        let index = highlighted.flatMap { choices.firstIndex(of: $0) } ?? (step > 0 ? -1 : 0)
        highlighted = choices[(index + step + choices.count) % choices.count]
    }

    private func activate(_ choice: WorkSwitcherSelection) {
        choice.apply(to: model) {
            if let openAttentions {
                openAttentions()
            } else {
                openWindow(id: "attentions")
            }
        }
        dismiss()
    }
}

/// Give the popup a real first responder, independent of the macOS setting
/// that makes buttons keyboard-focusable. Only this popup receives the keys.
private struct WorkSwitcherKeyboard: NSViewRepresentable {
    var handle: (UInt16) -> Bool

    func makeNSView(context: Context) -> KeyView { KeyView() }
    func updateNSView(_ view: KeyView, context: Context) { view.handle = handle }

    final class KeyView: NSView {
        var handle: (UInt16) -> Bool = { _ in false }
        override var acceptsFirstResponder: Bool { true }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.window?.makeFirstResponder(self)
            }
        }

        override func keyDown(with event: NSEvent) {
            if !handle(event.keyCode) { super.keyDown(with: event) }
        }
    }
}

extension ToolbarContent {
    /// On Liquid Glass toolbars adjacent items share one capsule; keep the
    /// switcher in its own so it does not merge with the Mode picker.
    @ToolbarContentBuilder
    func separatedFromNeighborGlass() -> some ToolbarContent {
        if #available(macOS 26.0, *) {
            self.sharedBackgroundVisibility(.hidden)
        } else {
            self
        }
    }
}
