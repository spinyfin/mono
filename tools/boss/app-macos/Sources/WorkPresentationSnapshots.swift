import Foundation

/// Layout equality intentionally excludes row payloads. A renamed card or a
/// worker tick belongs to the row, not the column's membership/layout.
///
/// INVARIANT: `patchWorkPayloads` updates `cachedSectionsByColumn` and
/// `cachedItemsByColumn` in place without rebuilding `cachedBoardLayout`, so
/// `section.items` payloads inside a cached `WorkBoardSectionLayout` may be
/// stale after a presentation-only patch. Consumers of `WorkBoardLayout` must
/// read only section metadata (`id`, `title`, `isCollapsible`,
/// `defaultExpanded`, `projectID`, `groupKey`, `queueBannerText`, `countLabel`)
/// and item ordering/IDs (`itemIDs` / `section.items.map(\.id)`). Live task
/// payloads must be read by ID through `WorkCardRenderState` or
/// `model.task(withID:)`.
struct WorkBoardSectionLayout: Equatable {
    let section: WorkBoardSection
    let itemIDs: [String]

    init(_ section: WorkBoardSection) {
        self.section = section
        itemIDs = section.items.map(\.id)
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.itemIDs == rhs.itemIDs
            && lhs.section.id == rhs.section.id
            && lhs.section.title == rhs.section.title
            && lhs.section.isCollapsible == rhs.section.isCollapsible
            && lhs.section.defaultExpanded == rhs.section.defaultExpanded
            && lhs.section.projectID == rhs.section.projectID
            && lhs.section.groupKey == rhs.section.groupKey
            && lhs.section.queueBannerText == rhs.section.queueBannerText
            && lhs.section.countLabel == rhs.section.countLabel
            && lhs.section.count == rhs.section.count
            && lhs.section.expandedOverride == rhs.section.expandedOverride
    }
}

struct WorkBoardLayout: Equatable {
    let columns: [WorkBoardColumnKey: [WorkBoardSectionLayout]]
    let projects: [String: WorkProject]
    let cardIDs: [WorkBoardColumnKey: [String]]
    let cardIDSets: [WorkBoardColumnKey: Set<String>]
    let revealTarget: String?
    let revealGeneration: UUID

    @MainActor
    init(model: ChatViewModel) {
        if let cached = model.cachedBoardLayout,
           cached.revealTarget == model.revealScrollTarget,
           cached.revealGeneration == model.revealGeneration {
            self = cached
            return
        }
        NavigatorWorkCounters.shared.record(.boardLayoutBuild)
        UIUpdateCounters.shared.recordBoardLayoutBuild()
        model.boardDiagnostics.recordRebuild("layout-build", reason: model.cachedBoardLayout.map {
            $0.revealTarget != model.revealScrollTarget ? "reveal-target-changed" : "reveal-generation-changed"
        })
        columns = Dictionary(uniqueKeysWithValues: WorkBoardColumnKey.allCases.map {
            ($0, model.workSections(in: $0).map(WorkBoardSectionLayout.init))
        })
        cardIDs = columns.mapValues { $0.flatMap(\.itemIDs) }
        cardIDSets = cardIDs.mapValues(Set.init)
        projects = Dictionary(model.projectsForSelectedProduct.map { ($0.id, $0) }, uniquingKeysWith: { _, new in new })
        revealTarget = model.revealScrollTarget
        revealGeneration = model.revealGeneration
        model.cachedBoardLayout = self
    }
}

struct WorkSidebarSnapshot: Equatable {
    let products: [WorkProduct]
    let selectedProduct: WorkProduct?
    let projects: [WorkProject]
    let counts: WorkSidebarCounts
    let selectedProjectIDs: Set<String>
    let archivingProjectIDs: Set<String>
    let attentionItems: [WorkAttentionItem]
    let isConnected: Bool
    let editorialControlsEnabled: Bool
    let choresOnly: Bool
    let hasProjectFilters: Bool
    let includeChores: Bool
    let blockedOnly: Bool
    let showParked: Bool
    let showArchived: Bool

    @MainActor
    init(model: ChatViewModel) {
        products = model.activeProducts
        selectedProduct = model.selectedProduct
        projects = model.projectsForSelectedProduct
        counts = model.sidebarCounts
        selectedProjectIDs = model.selectedProjectFilterIDs
        archivingProjectIDs = model.archivingProjectIDs
        attentionItems = model.selectedProductOpenAttentionItems.filter { $0.kind != "deferred_scope_candidate_notice" }
        isConnected = model.isConnected
        editorialControlsEnabled = model.isEditorialControlsEnabled
        choresOnly = model.filterToChoresOnly
        hasProjectFilters = model.hasProjectFilters
        includeChores = model.includeChores
        blockedOnly = model.showBlockedOnly
        showParked = model.showParked
        showArchived = model.showArchivedProjects
    }
}
