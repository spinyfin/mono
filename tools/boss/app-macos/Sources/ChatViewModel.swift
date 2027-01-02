import Foundation
import ProcessExitGuard
import os.log
#if canImport(AppKit)
import AppKit
#endif

/// Every `workErrorMessage` is also written here, so a failure the user
/// dismissed (or never noticed on the passive banner) stays recoverable
/// from the unified log.
private let workNoticeLog = Logger(subsystem: "dev.spinyfin.bossmacapp", category: "work-notice")

@MainActor
final class ChatViewModel: ObservableObject {
    private var presentationUpdateStore: WorkPresentationUpdates?
    var presentationUpdates: WorkPresentationUpdates {
        if let presentationUpdateStore { return presentationUpdateStore }
        let store = WorkPresentationUpdates(model: self)
        presentationUpdateStore = store
        return store
    }
    @Published var criticalPriorityRequests: [CriticalPriorityRequest] = []
    @Published var navigationMode: NavigationMode = .agents
    @Published var isConnected: Bool = false
    /// Full product list as reported by the engine, including archived
    /// rows. Keep the full set so id-based lookups (`product(withID:)`,
    /// work-tree merges) still resolve when a product was archived in
    /// another session; surfaces that let the user *select* a product
    /// should read [[activeProducts]] instead.
    @Published var products: [WorkProduct] = [] {
        didSet {
            notePublishedWorkInputChanged()
            coordinatorChat.threads.setProductSlugs(
                Dictionary(products.map { ($0.id, $0.slug) }, uniquingKeysWith: { first, _ in first })
            )
        }
    }

    /// Non-archived subset of [[products]], in the same sort order.
    /// This is what the sidebar Product picker, the Designs picker, and
    /// any other "products I work in actively" surface should bind to —
    /// archived products are history, not selection targets. Mirrors the
    /// CLI split: `boss product list` shows everything; the picker is
    /// for live products only.
    var activeProducts: [WorkProduct] {
        products.filter { $0.status != "archived" }
    }
    /// Whether `products` is the engine's answer yet. An empty list
    /// means "no products" only once this is `.loaded`.
    @Published var productListLoad: ProductListLoad = .notRequested
    @Published var projectsByProductID: [String: [WorkProject]] = [:] {
        didSet {
            cachedProjectsByID = nil
            notePublishedWorkInputChanged()
            refreshCoordinatorThreadRevealLabels()
        }
    }
    @Published var tasksByProjectID: [String: [WorkTask]] = [:] {
        didSet { notePublishedWorkInputChanged() }
    }
    @Published var choresByProductID: [String: [WorkTask]] = [:] {
        didSet { notePublishedWorkInputChanged() }
    }
    /// Revisions whose chain root is a chore. A revision inherits its
    /// `project_id` from the chain root (`insert_revision_in_tx`), so a
    /// chore-parented revision has none and cannot live in
    /// `tasksByProjectID`. Keyed by product so these rows still render as
    /// standalone Backlog/Doing cards and roll up under the parent chore's
    /// Review card. Without this bucket they were silently dropped at
    /// work-tree reception and invisible in the kanban (issue #789).
    @Published var productLevelRevisionsByProductID: [String: [WorkTask]] = [:] {
        didSet { notePublishedWorkInputChanged() }
    }
    /// Product-level work items (`project_id IS NULL`) that are neither
    /// chores nor revisions — `kind == "investigation"` today, and any
    /// future product-level kind the engine emits. The work-tree handler
    /// used to drop every non-revision product-level row on the floor,
    /// so an investigation with no project was invisible on the board even
    /// while a live worker produced against it (issue #886). Routing the
    /// catch-all here makes the omission impossible by construction: a new
    /// kind lands in a real bucket and renders instead of vanishing.
    @Published var productLevelTasksByProductID: [String: [WorkTask]] = [:] {
        didSet { notePublishedWorkInputChanged() }
    }
    @Published var taskRuntimesByID: [String: WorkTaskRuntime] = [:]
    /// Project-bucket keys in [[tasksByProjectID]] currently populated for
    /// each product, maintained incrementally by `applyWorkTree`. Lets a
    /// work-tree refresh evict exactly the stale buckets it's about to
    /// replace instead of scanning every product's buckets — without this,
    /// `applyWorkTree` cost grew with the total tasks/chores across every
    /// product ever viewed this session, not just the product being
    /// refreshed (see `ChatViewModel+WorkItemEvents.applyWorkTree`).
    var trackedProjectIDsByProductID: [String: Set<String>] = [:]
    var doneMetadataByProductID: [String: WorkDoneMetadata] = [:]
    var doneReferencesByProductID: [String: [String: WorkTask]] = [:]
    var appliedWorkTreeSequenceByProductID: [String: UInt64] = [:]
    let doneSectionCache = WorkDoneSectionCache()
    var runtimeIDsByProductID: [String: Set<String>] = [:]
    var revealHistoryProducts: Set<String> = []
    var doneRevealTargets: [String: String] = [:]
    @Published var repositoryHistoryByProductID: [String: [String]] = [:]
    @Published var doneHistory = WorkDoneHistoryState()
    var doneHistoryReveal = WorkDoneHistoryState()
    var revealLookup = RevealLookupState()
    var doneHistorySearchTask: Task<Void, Never>?
    var doneHistoryRuntimes: [String: WorkTaskRuntime] = [:]
    var retainedDoneHistoryFamily: [String: WorkTask] = [:]
    var doneFamilyRefresh = DoneFamilyRefreshState()
    var repositoryHistoryRequestedAt: [String: Date] = [:]
    @Published var missingProducedTaskIDs: Set<String> = []
    var producedTaskRevealRequestByID: [String: String] = [:]
    /// The one timer per product behind [[scheduleRefetch]], keyed by product
    /// id. A burst of invalidation-style events for the same product
    /// (bulk deletes, reorders, planner actions, `work_invalidated`)
    /// collapses into one `GetWorkTree` request — and one full-tree apply —
    /// plus one set of side-fetches, instead of one per event; see the
    /// "refetch storm" evidence in
    /// docs/investigations/task-population-latency-on-start-and-product-switch.md §10.2.
    var pendingWorkTreeRefetchTasks: [String: Task<Void, Never>] = [:]
    /// What each pending timer in [[pendingWorkTreeRefetchTasks]] will send
    /// when it fires, keyed by the same product id.
    var pendingRefetchBursts: [String: PendingRefetchBurst] = [:]
    var refetchCoalescingPolicy = RefetchCoalescingPolicy.standard
    /// The clock the per-product timers above and the resync timer below read
    /// and sleep on. Tests replace it with one they advance by hand.
    var refetchClock = RefetchClock.continuous
    /// Coalescing and backoff of `resync_required`, and the timer for the one
    /// refetch it has pending; see `ChatViewModel+ResyncRefetch.swift`.
    var resyncRefetchGate = ResyncRefetchGate()
    var pendingResyncRefetchTask: Task<Void, Never>?
    /// A resync was dropped by a disconnect or connect before it fired; the
    /// next connect owes the reads its burst doesn't cover.
    var resyncOnlyReadsOwed = false
    /// Part of `resyncOnlyReadsOwed`: a quota snapshot or refresh was awaited
    /// when the resync was dropped, so the cached quota read is owed too.
    var resyncQuotaReadOwed = false
    /// Outstanding whole-board and runtime-patch reads per product; see
    /// [[BoardReadFence]].
    var boardReadFences: [String: BoardReadFence] = [:]
    /// Which products have their first board snapshot, and how far the engine
    /// says the others have got. Published: the board shows a loading state
    /// instead of empty columns until the product is loaded. See
    /// [[BoardLoadTracker]].
    @Published var boardLoad = BoardLoadTracker()
    /// Views currently showing a task's execution history (card popover,
    /// transcript viewer, History tab — including a hidden prefetch), by
    /// task id, each identified by a per-view token. A task with no entry
    /// has no consumer: its history is not cached and is not refetched on
    /// invalidation.
    var executionsConsumerTokensByTaskID: [String: Set<UUID>] = [:]
    /// Subset of [[executionsConsumerTokensByTaskID]] whose views are
    /// actually on screen. Hidden History stays registered so it can
    /// prefetch and share a cache, but invalidations for background-only
    /// tasks mark [[executionsStaleTaskIDs]] instead of refetching.
    var executionsLiveConsumerTokensByTaskID: [String: Set<UUID>] = [:]
    /// Tasks whose cached rows missed an invalidation or a disconnect while
    /// no live consumer was showing them. A later activation or reconnect
    /// reloads them.
    var executionsStaleTaskIDs: Set<String> = []

    /// Projects whose navigator "Archive" gesture has been sent to the
    /// engine and not yet answered. This is the gesture's immediate
    /// feedback (the row dims and reads "Archiving…" the instant the menu
    /// item is clicked) — it is *not* an optimistic status: the project
    /// stays `active` in the store until the engine's `work_item_updated`
    /// reply lands, and a `work_error` / disconnect clears the pending
    /// state and surfaces the failure instead of leaving a ghost row.
    @Published var archivingProjectIDs: Set<String> = []

    /// Envelope request id of each in-flight archive → its project id, so
    /// a `work_error` carrying that id settles onto the right row.
    var archiveRequestProjectIDs: [String: String] = [:]

    /// Envelope request id of each in-flight Move Up/Down reorder → the card
    /// that was moved, so a refusal shows on that card rather than as a
    /// generic error banner.
    var reorderRequestTaskIDs: [String: String] = [:]

    /// Card whose "Add revision…" composer is open (see
    /// `performDragRefusalAction`). `nil` when no composer is showing.
    @Published var revisionComposerTaskID: String?
    /// Dependency edges keyed by product. Refreshed whenever the engine
    /// pushes a fresh `WorkTree` for that product. The kanban joins
    /// these against the task/chore/project name maps to render
    /// "Blocked by <prereq title>" on gated cards.
    @Published var dependenciesByProductID: [String: [WorkItemDependency]] = [:] {
        didSet { notePublishedWorkInputChanged() }
    }
    /// Attention items keyed by work-item id (product id for external-tracker
    /// items). Populated on product selection and on every workTree refresh.
    @Published var attentionItemsByWorkItemID: [String: [WorkAttentionItem]] = [:] {
        didSet { refreshSelectedProductAttentionCaches() }
    }
    /// Open `deferred_scope` attention items keyed by product id. See
    /// `ChatViewModel+DeferredScope.swift`.
    @Published var deferredScopeAttentionsByProductID: [String: [DeferredScopeAttention]] = [:] {
        didSet { cachedDeferredScopeAttentions = nil }
    }
    /// Attention item ids for which `accept_deferred_scope_attention` or
    /// `create_task_from_deferred_scope_attention` has been sent but neither
    /// the success push (`attentionItemUpdated`/`attentionItemConverted`) nor
    /// `work_error` has arrived yet. Drives the popover row's disabled
    /// "acting" state — published because the
    /// row reads it directly to know when to re-enable. Cleared wholesale on
    /// any `work_error` and on `.disconnected` (see
    /// `ChatViewModel+EventHandling.swift`) so a failed request or a dropped
    /// connection never leaves a row stuck disabled.
    @Published var deferredScopeActionInFlightIDs: Set<String> = []
    /// Task id → envelope id of the `answer_operator_question` awaiting the
    /// engine's reply. A task is present from the Yes/No click until its
    /// `work_item_updated` (success) or `operator_question_error` /
    /// `work_error` (refusal) arrives, or the connection drops. Drives the
    /// card's disabled-buttons state so a double click cannot answer twice.
    @Published var operatorAnswerInFlightByTaskID: [String: String] = [:]
    /// Task id → the answer being timed from its click to the card
    /// repainting. Not published: no view reads it. See
    /// `ChatViewModel+OperatorAnswerTiming.swift`.
    var operatorAnswerTimingByTaskID: [String: OperatorAnswerTiming] = [:]
    /// Task id → user-readable reason the last answer attempt was
    /// refused. Cleared by the next attempt or when a task update
    /// closes or replaces the question.
    @Published var operatorAnswerErrorByTaskID: [String: String] = [:]
    /// The question id each `operatorAnswerErrorByTaskID` entry was recorded for.
    var operatorAnswerErrorQuestionIDByTaskID: [String: String] = [:]
    /// Task id -> envelope id of an in-flight `trigger_pr_review` request.
    @Published var aiReviewStartInFlightByTaskID: [String: String] = [:]
    /// Plain-language error for a failed `trigger_pr_review` request, keyed
    /// by task id and shown inline in the AI review popover.
    @Published var aiReviewStartErrorByTaskID: [String: String] = [:]
    /// Task ids whose explicit review start was admitted by the engine
    /// (`pr_review_triggered`) and are waiting for the board refresh to flip
    /// `aiReviewState` to queued/running.
    @Published var aiReviewStartQueuedTaskIDs: Set<String> = []
    /// Start-review markers whose review was observed active; not published.
    var aiReviewStartAdmittedTaskIDs: Set<String> = []
    var aiReviewStartQueuedAt: [String: Date] = [:]
    static let queuedStartAIReviewTTL: TimeInterval = 120
    /// Attention *groups* keyed by product id — the agent-authored
    /// notification feature (attentions.md), distinct from the operational
    /// `attentionItemsByWorkItemID` store above. Loaded on product selection /
    /// work-tree refresh and kept live via `AttentionCreated` /
    /// `AttentionGroupUpdated` / `AttentionGroupActioned` pushes. Holds open
    /// groups plus any that flipped to actioned/dismissed this session (so the
    /// produced-artifact link lingers until the next full reload).
    @Published var attentionGroupsByProductID: [String: [AttentionGroup]] = [:] {
        didSet { refreshSelectedProductAttentionCaches() }
    }
    /// Attention group *members* keyed by `AttentionGroup.id`, in display
    /// order. Populated alongside [[attentionGroupsByProductID]].
    @Published var attentionMembersByGroupID: [String: [Attention]] = [:] {
        didSet { refreshSelectedProductAttentionCaches() }
    }
    /// Groups for the selected product, newest first. Refreshed when either
    /// attention input or the selected product changes so SwiftUI reads a
    /// stored value rather than sorting during body evaluation.
    @Published private(set) var selectedProductAttentionGroups: [AttentionGroup] = []
    /// Open groups for the selected product, ordered by score then recency.
    /// This is the Notifications toolbar badge source.
    @Published private(set) var selectedProductOpenAttentionGroups: [AttentionGroup] = []
    /// Unresolved operational attention items for the selected product.
    /// Sidebar body reads this stored list instead of filtering
    /// `attentionItemsByWorkItemID` during render.
    @Published private(set) var selectedProductOpenAttentionItems: [WorkAttentionItem] = []
    /// When true, attention-input `didSet` observers skip
    /// [[refreshSelectedProductAttentionCaches]] so a caller can mutate
    /// several dictionary keys and refresh once at the end (see
    /// `applyAttentionGroupsList`). Same shape as
    /// [[suppressWorkCacheInvalidation]].
    var suppressSelectedProductAttentionRefresh = false
    /// `attention_merges` provenance rows keyed by canonical `Attention.id`,
    /// fetched on demand for the merge-provenance affordance (score badge
    /// detail). Absent key means "not yet fetched", not "no merges".
    @Published var attentionMergesByAttentionID: [String: [AttentionMerge]] = [:]
    /// Inline refusal for a group whose generation no longer matches the
    /// body that submitted, keyed by group id. Cleared by the next attempt
    /// or when the group snapshot is replaced.
    @Published var attentionAnswerErrorByGroupID: [String: String] = [:]
    /// In-flight `answer_attention` / `action_attention_group` request ids
    /// mapped to the group they were for, so an engine refusal lands inline
    /// beside that group instead of the generic work error banner.
    var attentionRequestGroupByRequestID: [String: AttentionRequestGroup] = [:]
    /// Planner audit rows (`planner_runs`) keyed by project id, newest
    /// first — as returned by `list_planner_runs`. Fetched on demand by the
    /// popover and the inspector only; the kanban affordance itself renders
    /// from [[plannerRunSummaryByProjectID]]. Backs the Planner
    /// review/release/undo surface (design auto-populate-project-tasks-on-
    /// design-pr-merge.md task 10).
    @Published var plannerRunsByProjectID: [String: [PlannerRun]] = [:]
    /// Each project's latest settled planner run, blob-free, seeded from every
    /// `work_tree` snapshot and delta. This — not `list_planner_runs` — is what
    /// the kanban planner affordance renders from, so a board refresh costs no
    /// extra planner request.
    @Published var plannerRunSummaryByProjectID: [String: PlannerRunSummary] = [:]
    /// Project ids with an in-flight `release_project` or
    /// `unpopulate_project` request — disables the action buttons until
    /// the engine replies (or `workError` clears it on failure).
    @Published var plannerActionInFlightProjectIDs: Set<String> = []
    /// Project id whose Planner Run inspector sheet is presented, or `nil`.
    @Published var plannerInspectorProjectID: String? = nil
    /// Historical execution rows keyed by task id. Populated on demand when
    /// the transcript viewer window sends `list_executions`. Cleared per-task
    /// before each fresh fetch so the viewer never shows stale rows.
    @Published var executionsByTaskID: [String: [ExecutionVM]] = [:]
    /// Task ids with an in-flight `list_executions` request — tracked
    /// separately from [[executionsByTaskID]] because a Swift dictionary
    /// drops a key entirely on `= nil`, so the dictionary alone can't tell
    /// "still loading" apart from "a `workError` arrived while loading".
    /// Cleared on success ([[executionsByTaskID]] gets its rows) or failure
    /// (see [[executionsLoadFailureByTaskID]]).
    var executionsInFlightTaskIDs: Set<String> = []
    /// Failure reason keyed by task id, set when a `workError` arrives
    /// while that task's `list_executions` request was in flight. Cleared
    /// at the start of the next [[loadExecutions(taskId:)]] call. The
    /// transcript viewer renders this instead of spinning forever — see
    /// [[TranscriptViewerView.executionList]].
    @Published var executionsLoadFailureByTaskID: [String: String] = [:]
    /// Screenshot-evidence rows keyed by task id. Populated on demand when
    /// the attachment viewer window sends `list_attachments_for_work_item`.
    /// Cleared per-task before each fresh fetch, mirroring
    /// [[executionsByTaskID]].
    @Published var attachmentsByTaskID: [String: [AttachmentVM]] = [:]
    /// Shared selection lets guide thumbnails select an image in an already-open viewer.
    @Published var selectedAttachmentIDByTaskID: [String: String] = [:]
    /// Task ids with an in-flight `list_attachments_for_work_item` request.
    /// Mirrors [[executionsInFlightTaskIDs]] for the same reason.
    var attachmentsInFlightTaskIDs: Set<String> = []
    /// Failure reason keyed by task id, set when a `workError` arrives
    /// while that task's attachment request was in flight. Mirrors
    /// [[executionsLoadFailureByTaskID]] — see
    /// [[AttachmentViewerView.attachmentList]].
    @Published var attachmentsLoadFailureByTaskID: [String: String] = [:]
    /// Transcript load state keyed by execution id. Populated on demand when
    /// the transcript viewer selects an execution (`execution_transcript`
    /// RPC). A `nil` (absent) entry means "not requested yet"; live
    /// executions can be re-fetched via [[refreshTranscript(executionId:)]].
    @Published var transcriptsByExecutionID: [String: TranscriptLoadState] = [:]
    /// Pending execution/run selection keyed by `taskId` so clicking a run
    /// link when that task's Transcripts window is already open updates its
    /// selection even though SwiftUI reuses the existing `TranscriptViewerRef`.
    @Published var pendingTranscriptSelectionByTaskID: [String: TranscriptSelectionRequest] = [:]
    /// Automations keyed by product id. Loaded when the Automations tab is
    /// entered or the selected product changes while the tab is active.
    @Published var automationsByProductID: [String: [AppAutomation]] = [:]
    /// Fetch state for the automations list keyed by product id. `nil` (absent)
    /// means no fetch has been issued yet; `.loading` means a request is in
    /// flight; `.loaded` means the response arrived; `.failed` means the fetch
    /// failed (connection dropped while in flight).
    @Published var automationsFetchStateByProductID: [String: AutomationsFetchState] = [:]
    /// Open-task counts keyed by automation id. Refreshed alongside the list.
    @Published var openTaskCountByAutomationID: [String: Int] = [:]
    /// Row summaries never replace the complete, collapsed run history.
    @Published var latestRunByAutomationID: [String: AppAutomationRun] = [:]
    var automationsIsVisible = false
    var visibleAutomationHistoryID: String?
    /// Run history is fetched only for the mounted detail row.
    @Published var automationRunsByID: [String: [AppAutomationRun]] = [:]
    /// The automation currently selected in the Automations tab detail pane.
    @Published var selectedAutomationID: String?
    /// Editorial-action audit rows keyed by product id. Populated on demand
    /// when the Editorial Controls sheet is opened for a product.
    @Published var editorialActionsByProductID: [String: [EditorialAction]] = [:]
    /// Fetch state for the editorial-actions list keyed by product id.
    @Published var editorialActionsFetchStateByProductID: [String: AutomationsFetchState] = [:]
    /// When non-nil, the Editorial Controls sheet is presented for this product id.
    @Published var editorialControlsProductID: String?
    @Published var selectedWorkProductID: String? {
        didSet {
            notePublishedWorkInputChanged()
            refreshSelectedProductAttentionCaches()
            // Every path that changes the chooser funnels through this
            // property — explicit selection, card reveal, the archived-product
            // fallback — so reporting here is what keeps the engine's copy
            // from drifting, rather than having each call site remember.
            if oldValue != selectedWorkProductID {
                if !isRestoringWorkSelection, let id = selectedWorkProductID { selectionHistory.useProduct(id) }
                reportSelectedProductToEngine()
                coordinatorChat.setSelectedProduct(id: selectedWorkProductID)
            }
        }
    }

    /// Refresh derived selected-product collections whenever their inputs
    /// change. Keeping the sort and open-item filter here removes them from
    /// SwiftUI body evaluation. No-op while a batch mutation is in flight
    /// under [[suppressSelectedProductAttentionRefresh]].
    func refreshSelectedProductAttentionCaches() {
        guard !suppressSelectedProductAttentionRefresh else { return }
        let productID = currentSelectedProductID
        let groups = productID.flatMap { attentionGroupsByProductID[$0] } ?? []
        let sortedGroups = groups.sorted { $0.createdAt > $1.createdAt }
        selectedProductAttentionGroups = sortedGroups
        selectedProductOpenAttentionGroups = sortedGroups
            .filter(\.isOpen)
            .sorted { lhs, rhs in
                let lhsScore = maxItemScore(forGroup: lhs.id)
                let rhsScore = maxItemScore(forGroup: rhs.id)
                if lhsScore != rhsScore { return lhsScore > rhsScore }
                return lhs.createdAt > rhs.createdAt
            }
        selectedProductOpenAttentionItems = productID.map { id in
            (attentionItemsByWorkItemID[id] ?? []).filter { $0.resolvedAt == nil }
        } ?? []
    }

    /// Run `body` without attention-input `didSet` observers refreshing the
    /// selected-product caches, so the caller can finish with one refresh.
    func withSuppressedSelectedProductAttentionRefresh(_ body: () -> Void) {
        let wasSuppressed = suppressSelectedProductAttentionRefresh
        suppressSelectedProductAttentionRefresh = true
        defer { suppressSelectedProductAttentionRefresh = wasSuppressed }
        body()
    }
    @Published var selectedProjectFilterIDs: Set<String> = [] {
        didSet {
            boardDiagnostics.record("project-filter", ["projects": selectedProjectFilterIDs.sorted()
                .map { boardDiagnostics.token($0) }.joined(separator: ",")])
            if !isRestoringWorkSelection, let productID = selectedWorkProductID {
                selectionHistory.useProjects(selectedProjectFilterIDs.subtracting(oldValue), productID: productID)
            }
            notePublishedWorkInputChanged()
        }
    }
    /// When true, the board shows all project-less work items (chores,
    /// investigation tasks, etc.) and their revisions. Mutually exclusive
    /// with `selectedProjectFilterIDs`.
    @Published var filterToChoresOnly: Bool = false {
        didSet { notePublishedWorkInputChanged() }
    }
    @Published var includeChores: Bool = true {
        didSet { notePublishedWorkInputChanged() }
    }
    @Published var showBlockedOnly: Bool = false {
        didSet { notePublishedWorkInputChanged() }
    }
    @Published var showArchivedProjects: Bool = false {
        didSet { notePublishedWorkInputChanged() }
    }
    /// When false (the default) parked tasks, chores and projects' tasks are
    /// left off the board. When true they are added back in their lifecycle
    /// columns, each carrying a "Parked" chip; un-parked rows are never hidden
    /// by it.
    @Published var showParked: Bool = false {
        didSet { notePublishedWorkInputChanged() }
    }
    /// The park confirmation sheet's target, presented from `ContentView`.
    @Published var pendingParkRequest: ParkRequest?
    var navigatorRevealRootID: String?
    @Published var navigator = WorkNavigatorState()
    @Published var selectedWorkCardID: String? {
        didSet {
            // A retained Navigator root can outlive the task store after a
            // deletion event. Re-resolving that id would wipe retainedTask
            // and the removal notice.
            guard let id = selectedWorkCardID, task(withID: id) != nil else { return }
            selectNavigatorRoot(id)
        }
    }
    /// Task id that the reveal animation is currently highlighting.
    /// Set after viewport confirmation; cleared after 1.5 s. Views observe
    /// this to apply a transient border-glow overlay on the matching
    /// card.
    @Published var revealHighlightID: String?
    /// Set of task IDs that should be highlighted as the actionable
    /// prerequisite frontier when the pointer is over a Dependency
    /// badge. Computed by `setDepBadgeHover`; cleared when the pointer
    /// leaves the badge. Views observe this to apply a transient
    /// amber border on every frontier card.
    @Published var depFrontierHighlightIDs: Set<String> = []
    /// Revision-hover state lives outside this broad `ObservableObject`.
    /// Each mounted card observes one keyed cell from the store, so hovering
    /// an "In revision" badge does not invalidate every board section.
    let revisionHighlightStore = WorkBoardRevisionHighlightStore()
    /// Last parent id delivered to `setRevisionBadgeHover`. A repeated enter
    /// for the same parent is a no-op string compare before any revision scan.
    var lastRevisionHoverParentID: String?

    /// Read-only aggregate used by tests; views observe keyed cells and must
    /// not read this. Intentionally not `@Published`.
    var revisionHighlightIDs: Set<String> {
        revisionHighlightStore.highlightedIDs
    }
    /// Task id that scroll views should bring into the visible area.
    /// Retained until viewport confirmation or failure. The generation
    /// distinguishes repeated requests for the same card from stale work.
    @Published var revealScrollTarget: String?
    @Published var revealGeneration = UUID()
    var revealCompletion: ((EngineRevealResult) -> Void)?
    var revealProductID: String?
    var revealDeadlineToken = UUID()
    /// How long a reveal waits for the target's product tree, and then
    /// again for the card to confirm it is visible, before it fails.
    static let revealDeadline: TimeInterval = 3
    /// Schedules the work that fails a reveal once `revealDeadline` has
    /// elapsed. Production arms a main-queue timer. Tests replace this
    /// with a scheduler that captures the work and fires it on demand,
    /// so a deadline can be shown to fire — or to be a stale no-op —
    /// without sleeping the real interval out.
    var revealDeadlineScheduler: (@escaping @MainActor () -> Void) -> Void = { work in
        DispatchQueue.main.asyncAfter(deadline: .now() + ChatViewModel.revealDeadline) {
            work()
        }
    }
    weak var revealBoardViewport: NSView?
    /// Task id whose card should be scrolled to once its product's
    /// work tree arrives. Used when a reveal crosses a product
    /// boundary — `revealWorkCard` sets this and the `workTree`
    /// event handler resolves it against the newly loaded board.
    var pendingRevealScrollID: String?
    /// Whether a project filter was active when the deferred reveal began,
    /// so the filter is reconciled against the target once its tree loads.
    var pendingRevealReconcilesProjectFilter = false
    @Published var workBoardGrouping: WorkBoardGrouping = .none {
        didSet { notePublishedWorkInputChanged() }
    }
    @Published var selectedWorkNodeID: WorkNodeID?
    @Published var pendingWorkCreateRequest: WorkCreateRequest?
    @Published var pendingWorkEditRequest: WorkEditRequest?
    /// Failure report for the passive `WorkNoticeBanner` in the window's
    /// titlebar chrome (`ContentView.chromeBanners`): engine `work_error`
    /// replies, failed reveals, broken doc pointers, and so on. Setting a
    /// non-nil value shows (or replaces) the banner; `nil` hides it. This
    /// is never presented modally — a modal would steal focus from
    /// whatever the user is doing and block the window for a message
    /// they often cannot act on. Every value is also logged, so a
    /// dismissed message is still recoverable from the unified log.
    @Published var workErrorMessage: String? {
        didSet {
            preserveWorkErrorAcrossUpdates = false
            guard let workErrorMessage, workErrorMessage != oldValue else { return }
            workNoticeLog.error("\(workErrorMessage, privacy: .public)")
        }
    }

    /// Request-correlated refusals may overtake older board updates. Keep
    /// them visible until dismissal, replacement, or a new action clears them.
    var preserveWorkErrorAcrossUpdates = false

    func clearWorkErrorAfterUpdate() {
        if !preserveWorkErrorAcrossUpdates, workErrorMessage != nil { workErrorMessage = nil }
    }

    /// Explicit dismissal from the banner's close control; the same
    /// clearing many flows already do before starting a fresh action.
    func dismissWorkErrorMessage() {
        workErrorMessage = nil
    }
    @Published var disconnectedActionNotice: String?
    var uncertainActionNotice: String?
    /// One entry per drop that left actions unconfirmed; cleared only by
    /// `acknowledgeUncertainActions`.
    var uncertainActionMessages: [String] = []
    var unsavedActionNotice: String?
    var retryingDisconnectedActions = false
    /// Mirror of `engine.hasUnsentActions`, refreshed on connection and
    /// action events so the banner never queries the engine from a view body.
    @Published var hasUnsentActions = false
    /// Current state of an in-flight `evaluate_editorial_rules` RPC.
    @Published var editorialEvaluationState: EditorialEvaluationState = .idle
    @Published var workSearchText: String = "" {
        didSet {
            guard oldValue != workSearchText else { return }
            if !suppressWorkCacheInvalidation {
                invalidateWorkCache(.boardLayout)
            }
            if oldValue.trimmingCharacters(in: .whitespacesAndNewlines) != workSearchText.trimmingCharacters(in: .whitespacesAndNewlines) {
                doneHistorySearchChanged(previouslyEmpty: oldValue.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
    }
    @Published var isBossPanelCollapsed: Bool = false
    @Published var bossPanelWidth: CGFloat = 380

    // MARK: - Ideas

    /// Ideas (markdown drafts) keyed by product id, as last synced from the
    /// engine — via `WorkTree.ideas` (the same invalidation pipeline that
    /// keeps the kanban live also keeps this in sync across sessions) and
    /// patched in place by this session's own `create_idea` / `update_idea`
    /// replies. A missing key means "not fetched yet", not "no ideas".
    @Published var ideasByProductID: [String: [WorkIdea]] = [:]
    /// The idea currently open in the Ideas editor, or `nil`. Not persisted
    /// across launches — mirrors `selectedAutomationID`.
    @Published var selectedIdeaID: String?
    /// In-memory draft state for the open idea, bound directly by
    /// `IdeasView`'s editor. Diverges from the corresponding `WorkIdea` in
    /// `ideasByProductID` whenever there is an unconfirmed edit in flight —
    /// see `ChatViewModel+Ideas.swift`.
    @Published var ideaDraftName: String = ""
    @Published var ideaDraftBody: String = ""
    /// Autosave status for the open idea's draft. See `IdeaSaveStatus`.
    @Published var ideaSaveStatus: IdeaSaveStatus = .idle
    /// Ids of ideas with an unsynced local draft on disk, mirrored in
    /// memory so `IdeasView`'s row list is a set lookup rather than a
    /// per-row filesystem stat on every render. Seeded once from
    /// `IdeaDraftCache.allIdeaIDsWithPendingDrafts` when the Ideas surface
    /// first appears, then kept in sync by `writeIdeaDraftToLocalCache`
    /// (insert) and every `IdeaDraftCache.clear` call site (remove). See
    /// `ChatViewModel+Ideas.swift`.
    @Published var ideaIDsWithPendingLocalDraft: Set<String> = []
    var hasSeededIdeaPendingDrafts = false
    /// Debounce handles for the two autosave tiers (local crash-floor
    /// write, engine `update_idea`). Cancelled and replaced on every
    /// keystroke — mirrors `pendingWorkTreeRefetchTasks`'s Task-based
    /// debounce. See `ChatViewModel+Ideas.swift`.
    var ideaLocalCacheTask: Task<Void, Never>?
    var ideaEngineSaveTask: Task<Void, Never>?
    /// The values most recently assigned while opening or creating an idea.
    /// `noteIdeaDraftEdited()` compares against this durable snapshot so a
    /// later SwiftUI `.onChange` can distinguish that assignment from a
    /// real keystroke without relying on a synchronous transient flag.
    var lastLoadedIdeaDraft: (id: String, name: String, body: String)?
    /// Directory `IdeaDraftCache` reads/writes for this view model. Tests
    /// override with a scratch directory so state machine coverage never
    /// touches the real Application Support tree.
    var ideaDraftCacheDirectory: URL = IdeaDraftCache.defaultDirectory
    /// Installed by `ContentView` once the coordinator's libghostty pane is
    /// wired up. Pastes text into the coordinator pane and submits it, as
    /// if it had been typed there. Returns `false` when no pane is
    /// attached (e.g. a Bazel build without GhosttyKit) so the caller can
    /// surface that instead of silently discarding the draft.
    var sendToCoordinatorHandler: ((String) -> Bool)?
    /// Live runtime state for every active worker, sourced from the
    /// engine's LiveWorkerState snapshot (`worker_live_states_list`
    /// event) and refreshed on each push from the `worker.live_states`
    /// topic. Drives the kanban Doing icon (working / waiting / idle
    /// / errored) and the per-pane titlebar pill — replaces the
    /// screen-scrape-only signal that always rendered "Claude
    /// Unknown".
    ///
    /// Held on its own `ObservableObject` so the high-rate hook
    /// traffic that drives this snapshot doesn't invalidate every
    /// view that observes `ChatViewModel` (toolbar, sidebar, Boss
    /// panel, ContentView root). Only the views that actually read
    /// live state subscribe to the store.
    let liveWorkerStates = LiveWorkerStateStore()
    /// Read-only views of workers on other hosts. Its own `ObservableObject`
    /// for the same reason as `liveWorkerStates`: snapshots arrive every few
    /// seconds and must not invalidate views that observe `ChatViewModel`.
    let remotePaneViewer = RemotePaneViewerModel()
    /// Conversations of the workers whose panes show one. Observable on its
    /// own, for the same reason as `liveWorkerStates`.
    let workerConversations = WorkerConversationStore()
    /// Native SwiftUI coordinator chat panel state. Its own `ObservableObject`
    /// so streaming updates never invalidate `ChatViewModel` or the Kanban board.
    let coordinatorChat = CoordinatorChatModel()
    /// Engine-owned membership; publish only when a card changes section,
    /// not for every tool/activity event in the high-rate live worker feed.
    @Published var doingSectionsByID: [String: DoingSection] = [:]
    /// Engine-owned dispatch order for queued cards; same publish discipline
    /// as `doingSectionsByID`.
    @Published var queuedDispatchByID: [String: QueuedDispatch] = [:]

    /// Per-installation settings snapshot, sourced from `get_settings`
    /// on Settings window open and kept in sync via `setting_set`
    /// echoes after every toggle. Empty until the Settings window is
    /// first opened in this session.
    @Published var engineSettings: [EngineSetting] = []
    /// Registered string/selection settings (coordinator models and efforts),
    /// sourced from `get_settings` and reconciled on `setting_set`.
    @Published var engineStringSettings: [EngineStringSetting] = []
    /// Desired versus running model and effort snapshot for both coordinators.
    @Published var coordinatorsConfig: CoordinatorsConfigSnapshot?
    /// Per-key inline validation/transport error from a rejected `set_setting`
    /// string write. Keyed by setting key so each control renders its own error
    /// inline without mutating stored settings or triggering a modal alert.
    @Published var stringSettingErrors: [String: String] = [:]
    /// Setting keys with an in-flight `set_setting` string write.
    @Published var pendingStringSettingKeys: Set<String> = []
    var pendingStringSettingRequests: [String: String] = [:]
    /// Registered integer settings (coordinator inactivity and retention),
    /// sourced from `get_settings` and reconciled on `setting_set`.
    @Published var engineIntSettings: [EngineIntSetting] = []
    /// Per-key inline validation/transport error from a rejected `set_setting`
    /// integer write.
    @Published var intSettingErrors: [String: String] = [:]
    /// Setting keys with an in-flight `set_setting` integer write.
    @Published var pendingIntSettingKeys: Set<String> = []
    var pendingIntSettingRequests: [String: String] = [:]

    /// Persisted off-machine backup configuration, from `get_offsite_backup`
    /// on Settings open and `offsite_backup_settings` after each save. `nil`
    /// until the engine first answers.
    @Published var offsiteBackup: OffsiteBackupSettings?
    @Published var offsiteEdit = OffsiteBackupEdit()

    /// All registered hosts, populated by `list_hosts` on Settings-pane
    /// appear and updated in-place by `host_result`, `host_updated`, and
    /// `host_removed` responses.
    @Published var registeredHosts: [EngineHost] = []

    /// Engine-side configuration health issues sourced from
    /// `get_engine_health` at session start and re-broadcast when
    /// pause/resume changes land. Empty means the engine is healthy.
    /// Banner kinds drive `EngineHealthBanner`; `automation_paused`
    /// is handled by the toolbar toggle instead. Settings still lists
    /// the full snapshot so a missing `ANTHROPIC_API_KEY` (or any later
    /// "missing config" surface) is impossible to miss (#699).
    @Published var engineHealthIssues: [EngineHealthIssue] = []

    /// Active operational conditions aggregated by the engine (`bossctl conditions`).
    @Published var engineConditions: [EngineCondition] = []

    /// Top-level mirror of the same `get_engine_health` reply. Surfaced
    /// in the Settings pane next to the (future) API-key field so
    /// "key set" / "key missing" is legible without parsing the
    /// `issues` list. `true` until the engine answers at least once,
    /// so the banner doesn't flash on a transient reconnect.
    @Published var engineAnthropicApiKeyPresent: Bool = true

    /// Current driver traffic split: how eligible, `standard`-reasoning
    /// implementation work is allocated between the `grok`, `claude`, `codex`,
    /// `agy`, `agy-3p`, and `kiro` shares. Sourced from `driver_traffic_split_result`, fetched
    /// on Settings-pane appear and confirmed after every
    /// `setDriverTrafficShare` call. This is the configured split;
    /// quota holds do not edit it.
    @Published var driverTrafficSplit: DriverTrafficSplit = .engineDefault
    /// Effective routing after quota holds, decoded from the same
    /// `driver_traffic_split_result`. Empty on older engines. Work-kind
    /// capabilities and explicit pins can restrict routing further.
    @Published var driverEffectiveRouting: DriverEffectiveRouting = .empty
    /// Whether the OpenRouter section found a saved API key. Nil until it has
    /// looked, so nothing claims a key is missing before then.
    @Published var openRouterKeyStored: Bool?
    /// Additive levels status from the same event. Empty until the engine
    /// answers; missing `levels` means an older engine and the stepper control.
    @Published var driverTrafficLevels: DriverTrafficLevelsStatus = .empty
    /// Hover/focus preview overlay. Nil when showing the confirmed split.
    @Published var driverTrafficPreviewSplit: DriverTrafficSplit?
    @Published var driverTrafficPreviewLevels: DriverTrafficLevelsStatus?
    /// True after the first `driver_traffic_split_result`, so a missing
    /// `levels` object can fall back to steppers without flashing them first.
    var driverTrafficLevelsKnown = false
    var driverTrafficLevelSetInFlight = false
    var pendingDriverTrafficLevelRequestId: String?
    var driverTrafficPreviewHover: (DriverSlug, DriverTrafficLevel)?
    var pendingDriverTrafficPreviewRequestId: String?
    @Published var codexSolPercentage: Int = 100

    /// Configured two-driver pre-merge code-review pair and the engine's
    /// sorted list of eligible review-capable drivers, sourced from
    /// `review_drivers_result` (fetched on connect and Settings appear, and
    /// pushed live on `review.drivers`). `eligibleReviewDrivers` stays empty
    /// until the engine answers so unavailable drivers cannot be chosen.
    @Published var reviewDrivers: ReviewDrivers = .engineDefault
    @Published var eligibleReviewDrivers: [String] = []
    /// Last engine-confirmed pair, kept so a rejected or dropped
    /// `set_review_drivers` can restore Settings instead of leaving the
    /// optimistic edit stuck (which also blocked retrying the same value).
    var confirmedReviewDrivers: ReviewDrivers = .engineDefault
    /// Envelope id of an in-flight `set_review_drivers`. `nil` when idle.
    var pendingReviewDriversRequestId: String?

    /// Why the engine refused the last checklist tick on a task, shown beside
    /// that task's checklist.
    @Published var checklistNoticeByTaskID: [String: String] = [:]
    /// Checklist ticks sent, by envelope id, so a refusal finds its task.
    var checklistRequestTaskIDs: [String: String] = [:]
    /// Open description viewer consumers, by view instance token, so a task
    /// from another product stays subscribed and refreshes on invalidation.
    var openDescriptionConsumersByToken: [UUID: (taskID: String, productID: String)] = [:]

    /// Per-driver provider quota usage, sourced from
    /// `driver_quota_usage_result`. Starts empty (`neverChecked`), which the
    /// Engine settings pane renders as "not checked yet" — deliberately not
    /// as three zeroes, which would read as full headroom before the engine
    /// has said anything at all.
    @Published var driverQuota: DriverQuotaSnapshot = .empty

    /// Whether a quota refresh request is outstanding. Drives the Refresh
    /// button's disabled state only; the pane itself never blocks on a
    /// fetch, and Settings opens regardless of whether one is in flight.
    @Published var isRefreshingDriverQuota: Bool = false

    /// Whether a Trunk org API token is currently configured (env override
    /// or Keychain), sourced from `trunk_status` — on Settings-pane appear,
    /// after a `TrunkSetToken` save, and on product-settings appear so the
    /// merge-mechanism control can warn when Trunk queue has no token.
    /// `nil` until the engine has answered at least once this session.
    @Published var trunkTokenConfigured: Bool?
    /// `"env"` / `"keychain"` when `trunkTokenConfigured` is `true`, mirrors
    /// `TrunkStatus.source`.
    @Published var trunkTokenSource: String?
    /// Live `getQueue` smoke-check outcome, mirrors `TrunkStatus.queueCheck`.
    /// `nil` when no token is configured, or when there is no
    /// `trunk_queue`-mechanism product yet to probe — see `trunkTokenNote`.
    @Published var trunkTokenQueueCheck: TrunkQueueCheck?
    /// Explains why `trunkTokenQueueCheck` is `nil`, mirrors
    /// `TrunkStatus.note`.
    @Published var trunkTokenNote: String?

    /// Engine metrics snapshot — every registered counter and gauge —
    /// sourced from `metrics_list_live` on Metrics pane open and
    /// refreshed by the pane's 5-second polling timer. Empty until the
    /// pane has been opened in this session.
    @Published var engineMetrics: [EngineMetric] = []

    /// Latest Token Usage rows reply, error and in-flight generation.
    /// Owned here so the window is a thin client of one engine round trip.
    @Published var tokenUsage = TokenUsageSessionState()
    @Published var tokenUsageSeries = TokenUsageSeriesSessionState()
    /// By stage tab: engine-computed spend per pipeline stage and driver.
    @Published var tokenUsageStageBreakdown = TokenUsageStageBreakdownSessionState()
    @Published var experimentUsage = TokenUsageSessionState()
    @Published var experimentOutcomes = ExperimentOutcomesSessionState()
    @Published var experimentRegistry = ExperimentRegistryState()
    @Published var reviewYield = UsageRequestState<ReviewYieldReport>()
    @Published var findingRejections = UsageRequestState<FindingDispositionReport>()
    @Published var solComparison = SolComparisonSessionState()
    /// Latest Top runs reply for the Token Usage window's Top runs tab.
    @Published var topRuns = TopCostSessionState()
    /// Per-work-item lifetime cost, keyed by work item id, for the cost section
    /// of the work-item detail views.
    @Published var workItemCosts: [String: WorkItemCostSessionState] = [:]
    /// Token Usage Routing tab: latest `list_route_decisions` reply.
    @Published var routeDecisions = RouteDecisionSessionState()
    /// Token Usage Capacity tab: latest `get_router_state` reply.
    @Published var routerState = UsageRequestState<RouterStateReport>()
    /// Per-execution routing decisions, keyed by execution id, for the work
    /// item route section.
    @Published var executionRoutes: [String: RouteDecisionSessionState] = [:]
    /// Filters and range of the last Routing tab request.
    var routeDecisionsSelection: String?
    /// Route sections on screen, by work item.
    var routeConsumerTokensByTaskID: [String: Set<UUID>] = [:]
    /// Executions updated while their decision request was in flight.
    var executionRoutesStale: Set<String> = []
    @Published var workItemHistories: [String: WorkItemHistoryState] = [:]
    var workItemHistoryRefreshTask: Task<Void, Never>?
    var workItemHistoryRefreshTaskID: String?
    /// The Activity window's feed, filters and paging.
    @Published var activityFeed = ActivityFeedState()
    var activityFeedVisible = false
    /// True while the feed's end-of-list footer is on screen, so an older-page
    /// load the footer could not start (a request was in flight, or the engine
    /// was unreachable) is started again once that clears.
    var activityFeedFooterVisible = false
    var activityFeedRefreshTask: Task<Void, Never>?
    /// Reopen/wake asked for a head refresh while another page was in flight.
    var activityFeedCatchUpPending = false
    /// Quiet time after a product update signal before the feed re-reads.
    /// Tests set this to zero so they do not wait the production ten seconds.
    var activityFeedRefreshDelay: Duration = .seconds(10)
    /// A pending request to show one work item's runs in the Token Usage window.
    /// The window consumes it (sets it back to nil) when it applies it.
    @Published var tokenUsageFocus: TokenUsageFocusRequest?

    /// Engine feature-flag snapshot, sourced from `list_feature_flags`
    /// on debug-pane open and kept in sync via `feature_flag_set`
    /// echoes after every toggle. Backs the Feature Flags window
    /// (incident 001 AI #5). Empty when the pane has never been opened
    /// in this session.
    @Published var featureFlags: [FeatureFlag] = [] {
        didSet {
            let statusClock = featureFlags.first { $0.name == CoordinatorChatClockPolicy.featureFlag }?.enabled ?? true
            if coordinatorChat.usesAgentStatusClock != statusClock {
                coordinatorChat.usesAgentStatusClock = statusClock
            }
            if workerConversations.usesAgentStatusClock != statusClock {
                workerConversations.usesAgentStatusClock = statusClock
            }
            let enabled = featureFlags.first { $0.name == CoordinatorChatFollowState.bottomVisibilityFlag }?.enabled ?? true
            if coordinatorChat.reconcilesBottomVisibility != enabled {
                coordinatorChat.reconcilesBottomVisibility = enabled
            }
            // Read on every board lookup and every card refresh; scan the
            // array once per change, not once per read. Defaults on until
            // the engine's snapshot arrives.
            let keyed = featureFlags.first { $0.name == "keyed_card_refresh" }?.enabled ?? true
            if keyedCardRefreshEnabled != keyed { keyedCardRefreshEnabled = keyed }
            let releaseOffscreen = featureFlags.first { $0.name == TerminalPaneSession.offscreenReleaseFlag }?.enabled ?? true
            if releaseOffscreenSurfacesEnabled != releaseOffscreen {
                releaseOffscreenSurfacesEnabled = releaseOffscreen
            }
        }
    }
    /// `keyed_card_refresh`, as of the last `featureFlags` change. Off makes
    /// every engine update refresh every mounted card.
    private(set) var keyedCardRefreshEnabled = true
    /// `release_offscreen_terminal_surfaces`, as of the last `featureFlags`
    /// change. Off keeps every shown worker terminal surface mounted until
    /// its worker detaches.
    private(set) var releaseOffscreenSurfacesEnabled = true
    /// Products whose automations list was requested to name automation-created
    /// cards. Not published: tracking a refetch must not refresh any card.
    var automationsProvenanceFetchInFlight: Set<String> = []
    /// The engine update that is applying right now, when it is keyed.
    var keyedCardRefresh: KeyedCardRefresh?
    @Published var flagCleanupResponses: [String: FlagCleanupPreview] = [:]
    @Published var flagCleanupErrors: [String: String] = [:]
    var flagCleanupRequests: [String: String] = [:]
    /// The subset of `flagCleanupRequests` that asked the engine to file a task.
    var flagCleanupFilingRequestIDs: Set<String> = []
    /// The latest just-filed cleanup task, confirmed in the Feature Flags pane.
    @Published var flagCleanupFiledNotice: FlagCleanupPreview?
    /// Live experiment listing from the same `list_feature_flags` snapshot,
    /// used to badge a switched-on experiment that is held by its lane.
    @Published var featureFlagExperiments: [ExperimentListEntry] = []

    /// Current GitHub OAuth auth state for github.com (OAuth device-flow
    /// design §3/§4). The engine owns a single per-host state; the app
    /// subscribes to the `github.auth` topic and refreshes this on every
    /// `git_hub_auth_state` push as the device flow advances. Backs the
    /// "GitHub account" subsection of the external-tracker settings.
    /// Defaults to `.disconnected` until the engine's first reply lands.
    @Published var gitHubAuthState: GitHubAuthState = .disconnected

    /// Last click's resolve result; never used to refresh or decide icon visibility.
    @Published var designDocStateByProjectID: [String: ProjectDesignDocState] = [:]
    var pendingProjectDesignDocOpen: WorkProject?
    /// Designs-tab markdown listings, keyed by product id. A missing
    /// entry means "not asked yet"; the value is the engine's classified
    /// outcome (loaded / no repo / unreachable / rate-limited / empty).
    /// Read and written by [[ChatViewModel+DesignDocs.swift]].
    @Published var designDocTreeByProductID: [String: DesignDocTreeState] = [:]
    /// Products with an outstanding listing request, so the tab can show
    /// a spinner without losing the previously-loaded listing underneath.
    @Published var designDocsLoadingProductIDs: Set<String> = []
    /// Fetched document bodies keyed by their full `(repo, path, ref)`
    /// triple. Keyed by the triple rather than held in a single
    /// "current document" slot so a slow fetch landing after the
    /// user clicked elsewhere cannot overwrite the visible document.
    @Published var designDocContentByRef: [DesignDocRef: DesignDocContent] = [:]
    /// The document the Designs tab reader pane is showing, if any.
    @Published var selectedDesignDocRef: DesignDocRef?
    /// Compact conflict rows, updated by pushes and open-PR recovery.
    @Published var conflictResolutions: [EngineAttemptListEntry] = [] {
        didSet { notePublishedWorkInputChanged() }
    }

    /// Compact CI rows, updated by pushes and open-PR recovery.
    @Published var ciRemediations: [EngineAttemptListEntry] = [] {
        didSet { notePublishedWorkInputChanged() }
    }

    /// True while buffered pushes are being replayed through `handle`, so the
    /// replay is not itself buffered again.
    var replayingRemediationEvents = false
    /// Whether the Activity tab is on screen; history reads are issued only then.
    var activityIsVisible = false
    /// Request id of the outstanding open-PR snapshot read, if any.
    var remediationStateRequestID: String?
    /// Lifecycle pushes received while a read (history or open-PR snapshot)
    /// was outstanding, keyed by request id and replayed when it returns.
    var remediationEventsDuringRead: [String: [EngineEvent]] = [:]
    /// The authoritative, merged attempt feed for Activity. Unlike the
    /// source-specific arrays above, these entries deliberately contain only
    /// shared list fields; a selected row loads its detailed record on demand.
    @Published var engineAttempts: [EngineAttemptListEntry] = []

    /// Engine-owned snapshot for the background-work toolbar affordance.
    /// Replaced atomically from `ListEngineAttempts` responses; the app
    /// must not filter or re-count by kind. Cleared on disconnect.
    @Published var backgroundWork: [BackgroundWorkItem] = []

    /// Canonical five-second cadence for the connection-scoped background
    /// snapshot poll. Tests shorten the instance property.
    nonisolated static let backgroundWorkPollInterval: TimeInterval = 5

    /// Polling interval used by `startBackgroundWorkPolling()`. Defaults
    /// to ``ChatViewModel.backgroundWorkPollInterval``; tests assign a shorter value.
    var backgroundWorkPollInterval: TimeInterval = ChatViewModel.backgroundWorkPollInterval

    /// Cancellable connection-scoped poller. Non-nil while connected.
    var backgroundWorkPollTask: Task<Void, Never>?

    /// Monotonic generation for in-flight snapshot requests so a late
    /// `limit = 0` poll cannot overwrite a newer event-triggered refresh.
    var backgroundWorkSendGeneration: UInt64 = 0
    var backgroundWorkAppliedGeneration: UInt64 = 0
    /// Independent of `backgroundWorkAppliedGeneration` so a history
    /// refresh that loses the snapshot race can still replace Activity.
    var attemptsAppliedGeneration: UInt64 = 0
    var backgroundWorkPending: [String: BackgroundWorkPendingRequest] = [:]

    /// Engine-backed Gatekeeper Digest snapshot (recent `gatekeeper_events`
    /// with recorded actions plus rolling `bg_coordinator.notes`). Drives
    /// `CoordinatorPaneTitlebar`'s activity button and `GatekeeperDigestWindow`.
    @Published var gatekeeperDigest: GatekeeperDigest = .empty
    /// Cached per-event details hydrated from `GetGatekeeperEvent` and digest
    /// snapshots, keyed by `gatekeeper_events.id`.
    @Published var gatekeeperEventDetailsByID: [String: GatekeeperEventDetail] = [:]
    @Published var isGatekeeperDigestLoading: Bool = false
    @Published var gatekeeperDigestError: String? = nil
    @Published var gatekeeperEventLoadingIDs: Set<String> = []
    @Published var gatekeeperEventErrorsByID: [String: String] = [:]
    @Published var gatekeeperWindowDigest: GatekeeperDigest = .empty
    @Published var gatekeeperWindowError: String?
    @Published var gatekeeperWindowRequestID: String?
    var gatekeeperWindowProductID: String?
    var gatekeeperWindowRequests: Set<String> = []
    var gatekeeperDigestPollTask: Task<Void, Never>?
    var gatekeeperDigestBurstStart: ContinuousClock.Instant?
    var gatekeeperDigestHasLoaded: Bool = false
    var isGatekeeperDigestWindowVisible: Bool = false
    var gatekeeperDigestPendingRequestID: String? = nil
    var gatekeeperDigestRequestGeneration: UInt64 = 0
    var gatekeeperDigestAppliedGeneration: UInt64 = 0
    var gatekeeperDigestPendingGenerationByRequestID: [String: UInt64] = [:]
    var gatekeeperEventPendingByRequestID: [String: String] = [:]
    var pendingGatekeeperDigestRefetchTask: Task<Void, Never>? = nil

    /// Source-specific records requested by selected Activity rows, keyed by
    /// their shared-list attempt id.
    @Published var engineAttemptDetails: [String: EngineAttemptRow] = [:]

    /// Detail-fetch errors keyed by the selected shared-list attempt id.
    @Published var engineAttemptDetailErrors: [String: String] = [:]

    /// The source-specific detail request currently awaiting an engine reply.
    var engineAttemptDetailRequestID: String?

    /// PR URLs whose most recent CI-remediation attempt succeeded,
    /// with the wall-clock timestamp the engine reported (or the local
    /// observation time as a fallback). Drives the `"✅ ci auto-fixed"`
    /// PR-card chip per design Q11; cards whose PR sits in this map
    /// with an age under [[badgeFreshnessWindow]] render the chip.
    @Published var recentlyClearedCIPRs: [String: Date] = [:]

    /// Per-PR snapshot of the most recent observed CI exhaustion event.
    /// Carries the (used, budget) pair the engine sent so the kanban
    /// card can render `🟧 ci failing (used/budget)` or
    /// `🛑 ci failing (exhausted)` chips per design Q11. Cleared from
    /// the front of the map when the matching PR returns to
    /// `in_review` (observed via `ciRemediationSucceeded`).
    @Published var ciFailureBadges: [String: CiFailureBadge] = [:]

    /// Rolling freshness window for the CI auto-fixed badge.
    static let ciBadgeFreshnessWindow: TimeInterval = 24 * 60 * 60

    /// Indirection for the OS URL opener used by [[openProjectDesignDoc(_:)]].
    /// Production defaults to `NSWorkspace.shared.open`; tests inject a
    /// recording stub so a `.resolved` click never hands a real GitHub
    /// blob URL to the OS during `swift test`. A test that fires the
    /// resolved branch without overriding this *will* pop the user's
    /// browser — see `ProjectDesignDocAffordanceTests` for the stub
    /// pattern.
    var urlOpener: (URL) -> Void = { url in
        #if canImport(AppKit)
        NSWorkspace.shared.open(url)
        #endif
    }

    /// Indirection for opening the in-app `DesignRendererView` window.
    /// Installed by [[ContentView]] using `@Environment(\.openWindow)`
    /// — the view model can't reach the SwiftUI environment directly,
    /// so the closure crosses the boundary. `nil` (the default for
    /// tests and headless contexts) falls the dispatcher back to the
    /// legacy `urlOpener(fileURL)` path that hands the file to the
    /// OS-registered `.md` handler.
    ///
    /// Wiring this closure is what swaps the project-card click
    /// affordance from `$EDITOR` to the in-app Textual renderer —
    /// chore #12 of [[project-design-doc-pointer.md]] and Q9's
    /// renderer-reuse acceptance.
    ///
    /// `didSet` notifies [[onDesignRendererWired]] the moment this
    /// becomes non-nil so observers (namely `AppDelegate`'s pending
    /// open-document buffer) can gate on "the renderer is actually
    /// wired" rather than on an unrelated signal like `chatModel`
    /// merely existing. `ContentView`'s `.task` and the `.task` that
    /// assigns `AppDelegate.chatModel` are two independent SwiftUI
    /// tasks with no ordering guarantee between them.
    var designRendererOpener: ((DesignRendererContent) -> Void)? {
        didSet {
            if designRendererOpener != nil {
                onDesignRendererWired?()
            }
        }
    }

    /// Fired once [[designRendererOpener]] is first wired to a non-nil
    /// closure. `AppDelegate` observes this to flush its pending
    /// markdown-open buffer at the correct time instead of racing on
    /// `chatModel` assignment.
    var onDesignRendererWired: (() -> Void)?

    /// Indirection for opening the `"async-markdown-viewer"` Window
    /// immediately, before the design doc has been fetched. Installed by
    /// [[ContentView]] via `@Environment(\.openWindow)`. When set, the
    /// raw-content path opens the window first (loading state) then
    /// resolves content into [[asyncMarkdownViewerVM]]. `nil` (tests and
    /// headless) falls back to [[openDesignDocFallback]].
    var asyncMarkdownViewerOpener: (() -> Void)?

    /// Opens the shared Settings controller, including from the product form's Trunk warning.
    /// Wired by BossMacApp using the same controller factory as the Settings menu.
    var settingsWindowOpener: (() -> Void)?

    /// Shared state for the `"async-markdown-viewer"` Window scene.
    /// The window observes this object to transition from loading →
    /// loaded/failed without needing to pass content through the
    /// `openWindow` value type.
    let asyncMarkdownViewerVM = AsyncMarkdownViewerViewModel()
    let prDiffs = PRDiffStore()
    let navigatorReviewGuides = NavigatorReviewGuideStore()

    /// In-flight engine fetch for the async markdown viewer (project /
    /// investigation doc icon). `applyProductDesignDocContent` updates
    /// the window only when the reply's triple matches this.
    var pendingAsyncViewerRef: DesignDocRef?
    var pendingAsyncViewerTitle: String = ""
    var pendingAsyncViewerArtifact: CommentArtifactRef?

    /// In-flight engine fetch for the async markdown viewer (review-guide
    /// affordance). `applyReviewGuideContent` updates the window only when
    /// the reply's version id matches this — the response-identity guard
    /// for a late reply racing a since-abandoned open. `nil` whenever the
    /// window is showing something else (a design doc, a task description).
    var pendingReviewGuideVersionId: String?
    /// The root task id the pending/open review-guide viewer belongs to —
    /// carried alongside `pendingReviewGuideVersionId` so the merge control
    /// and header metadata can resolve the live task without threading it
    /// through the loaded-content payload.
    var pendingReviewGuideRootTaskId: String?
    /// Envelope request id of the in-flight `get_review_guide_content`
    /// send. `WorkError` applies to this viewer only when it matches, so
    /// a merge/CI failure (or an abandoned guide's error after the user
    /// switched) cannot paint into the markdown window. Cleared on
    /// navigate-away, on a matching content reply, and on a matching
    /// failure. `nil` when nothing was sent (`sendLine` returned nil).
    var pendingReviewGuideRequestId: String?

    /// Request IDs for background generate-on-open calls, settled quietly.
    var reviewGuideOpenRequests: Set<String> = []

    /// Root task ids for which `retry_review_guide` has been sent but
    /// `review_guide_retry_queued` (or `work_error`) has not yet arrived.
    /// Guards against a duplicate tap on the card's Retry affordance.
    @Published var retryingReviewGuideRootTaskIDs: Set<String> = []
    @Published var reviewGuideRequestErrors: [String: String] = [:]
    var reviewGuideRequestErrorBaselines: [String: ReviewGuideErrorBaseline] = [:]
    var reviewGuideRequests: [String: String] = [:]

    /// The root task whose review guide the navigator's Review tab is showing
    /// right now, so one visit counts as one open however many times the tab's
    /// inputs change while it is up. Not published: nothing renders from it.
    var reviewGuideSurfaceRootTaskID: String?

    /// Indirection for opening the review-terminal window. Installed by
    /// [[ContentView]] using `@Environment(\.openWindow)`. Called on
    /// click (before the engine responds) so the window opens immediately
    /// in a loading state. `nil` in tests and headless contexts.
    var reviewTerminalOpener: (() -> Void)?

    /// Shared state for the `"review-terminal"` Window scene. Owned here
    /// and injected via EnvironmentObject so the window can observe the
    /// loading → ready transition without going through a value-type
    /// openWindow payload (which can't be updated after the window opens).
    let reviewTerminalVM = ReviewTerminalViewModel()

    /// Work item IDs for which `open_review_terminal` has been sent but
    /// `review_terminal_ready` (or `work_error`) has not yet arrived.
    /// Guards against a second click while the engine is still leasing.
    var openingReviewTerminalIDs: Set<String> = []

    /// Work item IDs for which `open_live_workspace_terminal` has been
    /// sent but `live_workspace_terminal_ready` (or `work_error`) has not
    /// yet arrived. Guards against a second click while the engine looks
    /// up the live execution's workspace.
    var openingLiveWorkspaceTerminalIDs: Set<String> = []

    /// Work item IDs for which `merge_when_ready` has been sent but
    /// `merge_when_ready_accepted` (or `work_error`) has not yet arrived.
    /// Guards against a duplicate tap while the engine is running the merge.
    @Published var mergingWhenReadyIDs: Set<String> = []
    var mergeRequestStartedAt: [String: ContinuousClock.Instant] = [:]
    var mergeRequestIDsByTaskID: [String: String] = [:]
    var mergeRequestBaselines: [String: MergeRequestBaseline] = [:]

    /// Which surface initiated each in-flight merge, keyed by work item id.
    /// Copied onto `MergeRevisionConfirmation.origin` when the engine asks
    /// for open-revision consent, so the dialog presents on that surface.
    var mergeRevisionConfirmationOrigins: [String: MergeRevisionConfirmationOrigin] = [:]

    let engine: EngineClient
    /// Routes engine comment RPC replies + `comments.artifact.*` invalidations
    /// to the open [`CommentLayer`]s. Injected into the markdown
    /// viewers via the `@EnvironmentObject` `ChatViewModel`.
    let commentBridge: CommentEngineBridge
    /// Test-only hook: forwarded to `EngineClient.outboundRecorder`
    /// so an XCTest can assert that the form's submit lands the
    /// expected `repo_remote_url` on the wire. The real socket write
    /// still runs (against a stub path that fails harmlessly in
    /// tests).
    var outboundRecorder: (([String: Any]) -> Void)? {
        get { engine.outboundRecorder }
        set { engine.outboundRecorder = newValue }
    }
    private let processController: EngineProcessController
    private let paths: BossEnginePaths
    private let socketPath: String
    let showSystemMessages: Bool
    private(set) var didStart = false
    private var didStartEngine = false
    private var didRecordEngineHandoff = false
    private let allowStartupInTestContext: Bool
    /// `false` for fixture-only models, which must never launch or contact an engine.
    private let startupEnabled: Bool
    /// Becomes `true` the first time the socket reaches `.ready`, so the
    /// Disconnected banner stays hidden during the initial-connect window.
    @Published private(set) var hasConnectedOnce = false
    @Published var showConnectionLostBanner = false // see ChatViewModel+Connection.swift
    static let connectionLostBannerDelay: TimeInterval = 2.0 // grace period before a disconnect may raise the banner
    var connectionGeneration = 0 // bumped on connect/disconnect; supersedes a stale banner-reveal
    var subscribedWorkTopics: Set<String> = []
    lazy var selectionHistory = WorkSelectionHistory(defaults: defaults)
    var isRestoringWorkSelection = true
    @Published var isWorkSidebarHidden = false {
        didSet { defaults.set(isWorkSidebarHidden, forKey: "boss.work.sidebarHidden") }
    }
    @Published var isDesignsSidebarHidden = false
    @Published var isIdeasSidebarHidden = false
    @Published var isAutomationsSidebarHidden = false {
        didSet { defaults.set(isAutomationsSidebarHidden, forKey: "boss.automations.sidebarHidden") }
    }
    let defaults: UserDefaults

    /// Notification manager for Review-lane transitions. Fires a system
    /// banner when a task reaches `in_review` while the app is backgrounded.
    let reviewNotifier = ReviewNotificationCenter()
    #if canImport(AppKit)
    private var appActivationObserver: NSObjectProtocol?
    private var appTerminationObserver: NSObjectProtocol?
    #endif

    /// Task IDs currently known to be in `in_review`. Populated from
    /// work-tree snapshots (without firing) on load/reconnect, and
    /// updated incrementally on `workItemUpdated` events. Guards against
    /// re-notifying for a task that was already in Review when the app
    /// launched or re-subscribed.
    var knownReviewTaskIDs: Set<String> = []

    let navigationModeDefaultsKey = "boss.navigationMode"
    let selectedWorkProductDefaultsKey = "boss.work.selectedProductID"
    let selectedProjectFilterIDsDefaultsKey = "boss.work.projectFilterIDs"
    let filterToChoresOnlyDefaultsKey = "boss.work.filterToChoresOnly"
    let includeChoresDefaultsKey = "boss.work.includeChores"
    let showBlockedOnlyDefaultsKey = "boss.work.showBlockedOnly"
    let showArchivedProjectsDefaultsKey = "boss.work.showArchivedProjects"
    let showParkedDefaultsKey = "boss.work.showParked"
    let workBoardGroupingDefaultsKey = "boss.work.grouping"
    let legacyReviewReadyOnlyDefaultsKey = "boss.work.reviewReadyOnly"
    let bossPanelCollapsedDefaultsKey = "boss.work.bossPanelCollapsed"
    let bossPanelWidthDefaultsKey = "boss.work.bossPanelWidth"

    init(
        paths: BossEnginePaths,
        defaults: UserDefaults = BossDefaults.store,
        processController: EngineProcessController? = nil,
        allowStartupInTestContext: Bool = false,
        startupEnabled: Bool = true
    ) {
        self.defaults = defaults
        self.paths = paths
        self.socketPath = paths.socketPath
        self.allowStartupInTestContext = allowStartupInTestContext
        self.startupEnabled = startupEnabled
        self.processController = processController ?? EngineProcessController(paths: paths, defaults: defaults)
        let showSystem = ProcessInfo.processInfo.environment["BOSS_SHOW_SYSTEM_MESSAGES"] ?? ""
        showSystemMessages = showSystem == "1" || showSystem.lowercased() == "true"
        engine = EngineClient(socketPaths: paths.socketPaths)
        commentBridge = CommentEngineBridge(engine: engine)
        // Reuse the app's existing long-lived connection as the supervision
        // liveness signal instead of opening a fresh probe socket to the
        // engine every poll tick (see EngineProcessController.livenessProbe).
        self.processController.livenessProbe = { [weak engine] in engine?.isReachable ?? false }

        commonInit()
        // Lets a Merge press record the item's PR and reviewed head.
        MergeClickLedger.shared.itemContext = { [weak self] id in
            self?.task(withID: id).map { MergeClickItemContext(prURL: $0.prURL, headSHA: $0.lastReviewedSha) }
        }
    }

    /// Test-only convenience: build a `ChatViewModel` whose engine
    /// paths are all derived from a single per-test `socketPath` so a
    /// test never touches the production pid file or control token.
    /// Mirrors the call shape `ChatViewModel(socketPath:)` that
    /// pre-issue-#705 tests used, but routes through
    /// `BossEnginePaths.forTest(...)` so the test-context refusal in
    /// `BossEnginePaths.production*()` still applies to anything that
    /// reaches for the canonical paths.
    convenience init(socketPath: String, defaults: UserDefaults = BossDefaults.store) {
        let paths = BossEnginePaths.forTest(
            socketPath: socketPath,
            pidPath: "\(socketPath).pid",
            controlTokenPath: "\(socketPath).token"
        )
        self.init(paths: paths, defaults: defaults)
    }

    private func commonInit() {
        defer { isRestoringWorkSelection = false }
        isWorkSidebarHidden = defaults.bool(forKey: "boss.work.sidebarHidden")
        isAutomationsSidebarHidden = defaults.bool(forKey: "boss.automations.sidebarHidden")
        navigator.mode = defaults.string(forKey: "boss.work.viewMode").flatMap(WorkViewMode.init(rawValue:)) ?? .kanban
        bindBoardReadObserver()
        bindRemotePaneViewer()
        bindWorkerConversations()
        bindCoordinatorChat()
        commentBridge.onSubmissionRejected = { [weak self] action in
            self?.showActionNotSaved(requestKind: action)
        }
        commentBridge.onSubmissionAccepted = { [weak self] in
            guard let self, self.unsavedActionNotice != nil else { return }
            self.unsavedActionNotice = nil
            self.showDisconnectedActionNotice()
        }

        if let rawMode = defaults.string(forKey: navigationModeDefaultsKey),
           let persistedMode = NavigationMode(rawValue: rawMode) {
            navigationMode = persistedMode
        }
        selectedWorkProductID = defaults.string(forKey: selectedWorkProductDefaultsKey)
        if let storedFilters = defaults.array(forKey: selectedProjectFilterIDsDefaultsKey) as? [String] {
            selectedProjectFilterIDs = Set(storedFilters)
        }
        filterToChoresOnly = defaults.bool(forKey: filterToChoresOnlyDefaultsKey)
        if defaults.object(forKey: includeChoresDefaultsKey) != nil {
            includeChores = defaults.bool(forKey: includeChoresDefaultsKey)
        }
        showBlockedOnly = defaults.bool(forKey: showBlockedOnlyDefaultsKey)
        showArchivedProjects = defaults.bool(forKey: showArchivedProjectsDefaultsKey)
        showParked = defaults.bool(forKey: showParkedDefaultsKey)
        // Remove the unused preference left by earlier builds.
        defaults.removeObject(forKey: legacyReviewReadyOnlyDefaultsKey)
        if let groupingRaw = defaults.string(forKey: workBoardGroupingDefaultsKey),
           let grouping = WorkBoardGrouping(rawValue: groupingRaw) {
            workBoardGrouping = grouping
        }
        isBossPanelCollapsed = defaults.bool(forKey: bossPanelCollapsedDefaultsKey)
        let savedWidth = defaults.double(forKey: bossPanelWidthDefaultsKey)
        if savedWidth > 0 {
            bossPanelWidth = savedWidth
        }

        processController.onOutputLine = { [weak self] line in
            self?.appendSystemMessage(line)
            // Engine handoff decisions (`[engine version-check …]`, `[engine upgrade]`,
            // `[engine launch]`) join the durable update trail for the launch that
            // completed or rolled back an update. No-op outside that context.
            UpdateLifecycle.recordEngineLine(line)
        }
        processController.onSupervisionStateChange = { [weak self] state in
            guard let self, self.engineSupervisionState != state else { return }
            self.engineSupervisionState = state
        }
        processController.onEngineReady = { [weak self] in
            self?.handleEngineReady()
        }

        bindEngineEventStream()

        reviewNotifier.onSelectDecision = { [weak self] taskID, productID in
            self?.revealWorkCard(taskID, productID: productID) { _ in }
        }
        reviewNotifier.configure()
        reviewNotifier.onSelectWorkItem = { [weak self] taskID in
            self?.setNavigationMode(.work)
            self?.selectWorkCard(taskID)
        }

        // In the AppKit-hosted macOS shell, the root SwiftUI `.task` can be
        // missed on some launches. Schedule the normal startup path here too so
        // the engine connection still comes up reliably.
        DispatchQueue.main.async { [weak self] in
            self?.startIfNeeded()
        }

        #if canImport(AppKit)
        // Kick PR-state reconcilers immediately when the user returns to Boss
        // from another app (e.g. after reviewing or merging a PR on GitHub).
        // The engine quiesces repeated kicks within a 15 s window so rapid
        // focus-toggle events don't hammer the GitHub API.
        //
        // `MainActor.assumeIsolated` is safe here because we pass `queue: .main`
        // — the closure always runs on the main queue, which is the main actor's
        // executor.
        appActivationObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.isConnected else { return }
                self.engine.sendKickPrReconcilers()
            }
        }
        // Save-on-window-close for the Ideas draft editor: a graceful quit
        // (Cmd-Q) fires this before the process exits, so an edit still
        // sitting inside the autosave debounce window (see
        // ChatViewModel+Ideas.swift) gets one last synchronous flush
        // instead of being lost to a debounce that never got to fire.
        appTerminationObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.willTerminateNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                self?.flushIdeaDraft()
            }
        }
        #endif
    }

    deinit {
        processController.stop()
        engine.stop()
    }

    func startIfNeeded() {
        guard startupEnabled, !didStart else { return }
        // Replayed clients are already connected and must not start a socket
        // reconnect loop that overwrites the fixture's connection state.
        if engine.simulateConnectedForTesting {
            didStart = true
            return
        }

        // Swap-on-startup fallback (design doc §4): if a staged update is ready and
        // the user is in automatic mode, replace the bundle *before* the engine
        // launches (so the new engine binary is what gets spawned), then hand off to
        // the detached relaunch helper and exit — it relaunches us into the new
        // version. If no swap applies, this returns false and we continue normally.
        // Placed here because this is the single chokepoint guaranteed to run before
        // `processController.start()`. See [[UpdateLifecycle]].
        if !allowStartupInTestContext, UpdateLifecycle.applyStartupSwapIfNeeded() {
            boss_exit_guard_expect_current_thread()
            exit(0)
        }

        UpdateLifecycle.recordStartup("engine-handoff-begin")
        didStart = true

        // UI tests drive explicit fixture clients and events directly. The
        // `commonInit` fallback schedules this method automatically, so do not
        // start either a real process or a reconnecting client from XCTest
        // unless a test explicitly opts in via `allowStartupInTestContext`.
        guard allowStartupInTestContext || !BossEnginePaths.isRunningInTestContext else { return }

        // After the startup swap above, which exits: restoring consumes the
        // saved composer text.
        OperatorAppUpdateDriver.shared.attach(chat: self)

        let autostart = allowStartupInTestContext
            || ProcessInfo.processInfo.environment["BOSS_ENGINE_AUTOSTART"] != "0"
        if autostart {
            let processController = self.processController
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                do {
                    try processController.start()
                    DispatchQueue.main.async {
                        self?.handleEngineReady()
                    }
                } catch {
                    DispatchQueue.main.async {
                        self?.appendSystemMessage(
                            "Failed to launch engine: \(error.localizedDescription)",
                            alwaysShow: true
                        )
                    }
                }
            }
        } else {
            startEngineIfNeeded()
        }
    }

    /// `true` while a user-initiated engine restart is running. The
    /// unreachable banner binds its "Restart engine" button to the
    /// inverse so a second click can't queue another terminate +
    /// relaunch on top of the first one (issue #697).
    @Published private(set) var isRestartingEngine = false
    /// App-managed engine recovery state. This is distinct from the socket
    /// connection state: the latter says whether a listener is reachable,
    /// while this says whether the app is actively replacing a dead listener
    /// or has exhausted its bounded retry policy.
    @Published private(set) var engineSupervisionState: EngineSupervisionState = .running

    func setIsRestartingEngineForTest(_ value: Bool) {
        isRestartingEngine = value
    }

    func setEngineSupervisionStateForTest(_ state: EngineSupervisionState) {
        engineSupervisionState = state
    }

    /// User-initiated recovery from the unreachable banner. Discovers the
    /// reachable engine by socket (token-auth shutdown RPC first, then a
    /// validated peer/pid-file SIGTERM/SIGKILL fallback) and
    /// relaunches it. The `EngineClient` reconnect loop picks the new
    /// socket up automatically once it accepts.
    ///
    /// Routes the terminate+launch through the same background queue
    /// `startIfNeeded()` uses so the main thread never blocks on
    /// `terminateEngine`'s up-to-5s SIGKILL wait. `isRestartingEngine`
    /// drives the banner button's `.disabled` state.
    func restartEngine() {
        guard startupEnabled else { return }
        guard !isRestartingEngine else { return }
        isRestartingEngine = true

        let processController = self.processController
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            var restartError: Error?
            do {
                try processController.restart()
            } catch {
                restartError = error
            }
            DispatchQueue.main.async {
                guard let self else { return }
                self.isRestartingEngine = false
                if let restartError {
                    self.appendSystemMessage(
                        "Failed to restart engine: \(restartError.localizedDescription)",
                        alwaysShow: true
                    )
                } else {
                    self.handleEngineReady()
                }
            }
        }
    }

    // MARK: - Pane bridge

    /// Handlers ContentView installs so the engine can drive libghostty panes
    /// through this model. The `engine_request` arms that call them live in
    /// [[ChatViewModel+EventHandling.swift]]; a build without GhosttyKit
    /// leaves them `nil` and those arms answer with a failure.
    var paneAttachHandler: ((EngineAttachRequest) -> EngineAttachResult)?
    var coordinatorPaneAttachHandler: ((EngineCoordinatorAttachRequest) -> EngineCoordinatorAttachResult)?
    /// Runs before any request that can make the engine launch the coordinator.
    var coordinatorSessionPreparationHandler: (() -> Void)?
    var paneDetachHandler: ((String) -> EngineReleaseResult)?
    var paneFocusHandler: ((String) -> EngineFocusResult)?
    /// Enumerates every slot the app currently hosts a session in,
    /// regardless of whether the engine has a live-tracked run for it.
    /// Backs `bossctl agents list --all`. `nil` build (Bazel without
    /// GhosttyKit) replies with an empty list — there is no pane
    /// allocator to enumerate.
    var paneListHostedHandler: (() -> [EngineHostedPaneEntry])?
    /// Invoked when the engine pushes `engine_pool_config`: forwards pool sizes to
    /// `WorkersWorkspaceModel` and records the engine's desired coordinator model.
    /// Parameters: workerSlots, automationSlots, reviewSlots, coordinatorModel.
    var panePoolConfigHandler: ((Int, Int, Int, String) -> Void)?
    /// Refresh finished labels after session registration or work-item changes.
    var executionLabelsInvalidatedHandler: (() -> Void)?
    /// Receives the engine's resolved labels for finished panes.
    var executionLabelsHandler: (([ExecutionWorkLabel]) -> Void)?

    /// The model and effort the engine would use for the next interactive
    /// coordinator creation. Paired with `attachedCoordinatorModel` /
    /// `attachedCoordinatorEffort` to make a replacement explicitly
    /// destructive instead of silently restarting a live conversation.
    var requestedCoordinatorModel: String?
    var requestedCoordinatorEffort: String?
    var attachedCoordinatorModel: String?
    var attachedCoordinatorEffort: String?
    var attachedCoordinatorSpawnToken: String?
    @Published var attachedCoordinatorBackend: CoordinatorBackend = .terminal
    var declinedCoordinatorRecreate: DeclinedCoordinatorRecreate?
    @Published var coordinatorModelRecreateConfirmation: CoordinatorModelRecreateConfirmation?
    @Published var coordinatorResetWaiting = false
    @Published var coordinatorResetDeliveryFailed = false
    /// Why the engine could not deliver the handoff request, as the engine
    /// stated it (which step failed and its reason). Shown verbatim under the
    /// delivery-failure banner; `nil` while no failure is being shown.
    @Published var coordinatorResetDeliveryFailureReason: String?
    @Published var coordinatorResetForced = false
    var pendingCoordinatorReset: (token: String, reason: CoordinatorRecreateReason)?

    /// The installed `claude` version, set only while the engine reports it
    /// as newer than what the running coordinator session actually launched
    /// with. Drives `CoordinatorUpdateBanner`; `nil` renders nothing. Clears
    /// itself the moment a reset makes the versions match again — there is
    /// no separate dismiss, since a wrong "up to date" reading is worse than
    /// the banner persisting until the user acts.
    @Published var coordinatorUpdateAvailable: String?

    /// The installed `claude-agent-acp` adapter version, set only while the
    /// engine reports it as newer than what the running chat session
    /// initialized with. Paired with `coordinatorUpdateAvailable` to drive
    /// `CoordinatorUpdateBanner`.
    @Published var coordinatorAdapterUpdateAvailable: String?

    /// True when the engine's `coordinator.auto_upgrade_when_idle` setting is
    /// enabled. Defaults to `true` before the first settings snapshot arrives,
    /// matching the engine's registry default.
    var isCoordinatorAutoUpgradeEnabled: Bool {
        engineSettings.first { $0.key == "coordinator.auto_upgrade_when_idle" }?.enabled ?? true
    }

    /// True when either Claude Code or the ACP adapter has a newer installed
    /// version pending for the running coordinator session.
    var hasCoordinatorUpdateAvailable: Bool {
        coordinatorUpdateAvailable != nil || coordinatorAdapterUpdateAvailable != nil
    }

    /// Whether the engine has confirmed this client is the registered app session.
    /// Reset on disconnect (see [[ChatViewModel+EventHandling.swift]]); set when
    /// `appSessionRegistered` is received.
    var isAppSessionRegistered = false

    private func handleEngineReady() {
        if !didRecordEngineHandoff {
            didRecordEngineHandoff = true
            UpdateLifecycle.recordStartup("engine-handoff-complete")
        }
        didStartEngine = true
        // Calling `engine.start()` when already disconnected resets any
        // accumulated reconnect backoff and connects immediately; when
        // already connected (`connection != nil`), it is a no-op.
        engine.start()
    }

    private func startEngineIfNeeded() {
        guard !didStartEngine else { return }
        didStartEngine = true
        engine.start()
    }

    /// Records a successful (re)connect. Exists so `hasConnectedOnce` can stay
    /// `private(set)` — `private` is file-scoped in Swift, and the `.connected`
    /// arm that flips it lives in [[ChatViewModel+EventHandling.swift]].
    func markConnected() {
        isConnected = true
        hasConnectedOnce = true
    }

    /// Cached output of `visibleWorkItems`. Filled lazily on read; reset to
    /// `nil` whenever a published input changes (see `invalidateWorkCache`).
    /// Keeps engine pushes that don't touch the work tree (e.g.
    /// `worker.live_states`) from re-walking the projects/tasks/chores trees.
    var cachedNavigatorSnapshot: NavigatorSnapshot?
    /// Survives invalidation so an unchanged rederivation keeps its revision.
    var lastNavigatorSnapshot: NavigatorSnapshot?
    var cachedNavigatorCompatibility: (message: String?, computed: Bool)?
    var cachedSidebarCounts: WorkSidebarCounts?
    var cachedParkedProjects: [String: WorkProject]?
    var cachedBoardLayout: WorkBoardLayout?
    var cachedVisibleItems: [WorkTask]?
    var cachedItemsByColumn: [WorkBoardColumnKey: [WorkTask]] = [:]
    let boardDiagnostics = BoardDiagnostics()
    var cachedSectionsByColumn: [WorkBoardColumnKey: [WorkBoardSection]] = [:]
    var cachedAmbiguousRepoNames: Set<String>?
    /// O(1) id → work-item index over every task/chore/revision bucket.
    /// Built lazily on first lookup after any change (see `rebuildTaskIndex`);
    /// replaces a linear scan of all four buckets per `task(withID:)` call.
    /// Full invalidation drops this; a same-bucket single-item update patches
    /// the entry in place via `patchTaskIndex(with:)` instead.
    var taskIndexByID: [String: WorkTask]?
    /// Id of the live item for each (product, short id), for origin links.
    /// Dropped with the task index; `patchTaskIndex` drops it only when an
    /// entry's short id or product changes, or an entry is new.
    var cachedOriginTaskIDs: [OriginKey: String]?
    var cachedDeferredWorkIndex: DeferredWorkIndex?
    var cachedDeferredScopeAttentions: [String: [String: [DeferredScopeAttention]]]?
    /// Backing storage for the `dependencyPrereqsByTaskID` / `gatingPrereqsByTaskID`
    /// accessors (in ChatViewModel+Dependencies). `nil` means "invalidated —
    /// rebuild on next read". Rebuilt lazily so a burst of engine events during
    /// startup coalesces into a single rebuild at the next render instead of one
    /// full graph walk per event.
    var cachedDependencyPrereqs: [String: [WorkDependencyRow]]?
    var cachedGatingPrereqs: [String: [WorkDependencyRow]]?
    /// Backing storage for `inReviewRevisions(forParentTaskID:)` /
    /// `doneRevisions(forParentTaskID:)` (ChatViewModel+BoardHelpers). `nil`
    /// means "invalidated — rebuild on next read". Before this cache
    /// existed, both accessors re-scanned every project's tasks and every
    /// product's revisions on EVERY call, and the kanban calls both once
    /// per visible card on every render. Any broad `@Published` change on
    /// this view model re-renders the whole board, so without this cache
    /// each such change re-runs an O(total tasks) scan once per card — a
    /// measured main-thread hot leaf during hover-while-scroll jank.
    /// Rebuilt lazily, same pattern as `cachedGatingPrereqs`.
    var cachedInReviewRevisionsByParentID: [String: [WorkTask]]?
    /// Backing storage for `activeRevisions(forParentID:)`, which every
    /// mounted card asks on every refresh.
    var cachedOpenRevisionsByChainRootID: [String: [WorkTask]]?
    /// Backing storage for `project(withID:)`.
    var cachedProjectsByID: [String: WorkProject]?
    var cachedDoneRevisionsByParentID: [String: [WorkTask]]?
    /// Backing storage for `workBoardRepoMode` (ChatViewModel+BoardHelpers).
    /// `nil` means "invalidated — rebuild on next read". `WorkBoardRepoMode.compute`
    /// scans every visible card and used to re-run on each kanban render/scroll
    /// frame as a top-of-stack main-thread leaf; same pattern as
    /// `cachedInReviewRevisionsByParentID`.
    var cachedWorkBoardRepoMode: WorkBoardRepoMode?

    /// When true, published work-input `didSet` observers skip the blanket
    /// `invalidateWorkCache()` so a caller can mutate buckets and then apply
    /// keyed invalidation itself (see `applyIncrementalTaskUpdate`).
    var suppressWorkCacheInvalidation = false

    /// Which derived work caches to drop. A single-item update only clears
    /// the subsets that item can affect; bulk / filter / edge changes still
    /// use `.all`.
    struct WorkCacheInvalidation: OptionSet {
        let rawValue: Int

        /// `cachedVisibleItems`, per-column items/sections, ambiguous-repo
        /// names, and `workBoardRepoMode`.
        static let boardLayout = WorkCacheInvalidation(rawValue: 1 << 0)
        /// O(1) id → task index (`taskIndexByID`).
        static let taskIndex = WorkCacheInvalidation(rawValue: 1 << 1)
        /// Dependency / gating prereq graphs.
        static let dependencies = WorkCacheInvalidation(rawValue: 1 << 2)
        /// In-review / done revision rollup caches.
        static let revisions = WorkCacheInvalidation(rawValue: 1 << 3)

        static let all: WorkCacheInvalidation = [
            .boardLayout, .taskIndex, .dependencies, .revisions,
        ]
    }

    /// Default entry point for published work-input changes: drop every
    /// derived cache. Prefer `invalidateWorkCache(_:)` from paths that know
    /// which subsets are affected.
    func invalidateWorkCache(file: StaticString = #fileID, line: UInt = #line, function: StaticString = #function) {
        invalidateWorkCache(.all, file: file, line: line, function: function)
    }

    /// Drop only the selected derived caches. Used by keyed single-item
    /// updates so a status flip does not rebuild the dependency graph or
    /// the full id index when bucket membership is unchanged.
    func invalidateWorkCache(
        _ keys: WorkCacheInvalidation,
        signalsPresentation: Bool = true,
        file: StaticString = #fileID, line: UInt = #line, function: StaticString = #function
    ) {
        if signalsPresentation {
            presentationUpdateStore?.workDataChanged(source: "invalidateWorkCache from \(file):\(line) \(function)")
        }
        boardDiagnostics.recordInvalidation(keys: String(keys.rawValue),
            source: "\(file):\(line):\(function)", affectsLayout: keys.contains(.boardLayout))
        if keys.contains(.boardLayout) {
            cachedBoardLayout = nil
            cachedSidebarCounts = nil
            cachedParkedProjects = nil
            cachedNavigatorSnapshot = nil
            cachedNavigatorCompatibility = nil
            cachedVisibleItems = nil
            cachedItemsByColumn.removeAll(keepingCapacity: true)
            cachedSectionsByColumn.removeAll(keepingCapacity: true)
            cachedAmbiguousRepoNames = nil
            cachedWorkBoardRepoMode = nil
        }
        if keys.contains(.taskIndex) {
            taskIndexByID = nil
            cachedOriginTaskIDs = nil
            cachedDeferredWorkIndex = nil
        }
        if keys.contains(.dependencies) {
            cachedDeferredWorkIndex = nil
            cachedDependencyPrereqs = nil
            cachedGatingPrereqs = nil
        }
        if keys.contains(.revisions) {
            cachedOpenRevisionsByChainRootID = nil
            cachedInReviewRevisionsByParentID = nil
            cachedDoneRevisionsByParentID = nil
        }
        if keys.contains(.taskIndex) {
            refreshCoordinatorThreadRevealLabels()
        }
    }

    /// Patch one entry of the live id index without dropping it. No-op when
    /// the index has not been built yet (lazy rebuild will pick up the new
    /// row). Call only when bucket membership is unchanged.
    func patchTaskIndex(with task: WorkTask) {
        // DeferredWorkIndex stores ancestry/relationship ids, never prose.
        // Its consumers read current text from taskIndexByID. A brief-only
        // edit must not make the next visible card rebuild the entire graph.
        var previous = taskIndexByID?[task.id]
        previous?.description = task.description
        previous?.updatedAt = task.updatedAt
        if previous != task { cachedDeferredWorkIndex = nil }
        guard taskIndexByID != nil else { return }
        if previous == nil || previous?.shortID != task.shortID || previous?.productID != task.productID {
            cachedOriginTaskIDs = nil
        }
        taskIndexByID?[task.id] = task
    }

    /// Published work-input `didSet` hook. Full invalidate unless a caller
    /// is mid-keyed mutation under `suppressWorkCacheInvalidation`.
    func notePublishedWorkInputChanged(file: StaticString = #fileID, line: UInt = #line, function: StaticString = #function) {
        guard !suppressWorkCacheInvalidation else { return }
        invalidateWorkCache(file: file, line: line, function: function)
    }

    /// Run `body` without the bucket `didSet` observers firing a full cache
    /// drop, so the caller can finish with keyed invalidation instead.
    func withSuppressedWorkCacheInvalidation(_ body: () -> Void) {
        let wasSuppressed = suppressWorkCacheInvalidation
        suppressWorkCacheInvalidation = true
        defer { suppressWorkCacheInvalidation = wasSuppressed }
        body()
    }

    /// Inline drag-refusal banner shown next to the source card when a
    /// drag from Blocked → Doing is rejected because the row still has
    /// unsatisfied gating prereqs (design item 11). Single-slot — the
    /// previous notice is replaced when a new refusal fires.
    @Published var dragRefusalNotice: DragRefusalNotice?

    /// Drag-to-Doing gestures whose `EvaluateDispatchAdmission` reply is
    /// still in flight, keyed by task id so several drags queued during a
    /// connection gap each keep their own continuation through Retry. A
    /// newer drag of the same task supersedes its earlier entry.
    var pendingDragAdmissionChecks: [String: PendingDragAdmissionCheck] = [:]
    /// Any in-flight admission check (nil when none).
    var pendingDragAdmissionCheck: PendingDragAdmissionCheck? { pendingDragAdmissionChecks.values.first }
    /// Confirmations that arrived while another pause-override alert was up.
    var queuedPauseOverrideConfirmations: [PauseOverrideConfirmation] = []

    /// Set once `EvaluateDispatchAdmission` reports an active, overridable
    /// pause and no other blocker — the confirmation dialog binds to this.
    /// `nil` means no confirmation is showing.
    @Published var pendingPauseOverrideConfirmation: PauseOverrideConfirmation?

    /// Live findings supplement keyed by PR series id. A late
    /// `GetReviewGuideSummary` reply for another series (or an unscoped
    /// poll) must not hide the on-screen series' status line; each series
    /// keeps its own entry until a nil reply arrives for that same series.
    @Published var reviewGuideFindingsBySeriesID: [String: ReviewGuideFindings] = [:]

    /// True while the `"async-markdown-viewer"` window is in the hierarchy.
    /// Viewer-origin merge confirmations fall back to the board when this
    /// is false so a confirmation always has a window to present in.
    @Published var isReviewGuideViewerWindowOpen = false {
        didSet {
            if oldValue && !isReviewGuideViewerWindowOpen { invalidateReviewGuideViewerPresentation() }
        }
    }

    var reviewGuideViewerPresentationID = UUID()
    var mergeViewerPresentationIDsByTaskID: [String: UUID] = [:]

    /// Bumped when a merge request made from the review-guide window is
    /// accepted by the engine; the window observes it and closes itself.
    /// Inline guides and the board never bump it.
    @Published var reviewGuideViewerCloseRequest = 0

    /// Set once `MergeConfirmationRequired` reports open revisions blocking
    /// an in-flight merge attempt — see `MergeRevisionConfirmation`.
    @Published var pendingMergeRevisionConfirmation: MergeRevisionConfirmation?

    /// Confirmations for other tasks that arrived while
    /// `pendingMergeRevisionConfirmation` was already showing a different
    /// task's dialog. Presented one at a time, FIFO, once the current
    /// dialog is resolved — so a second concurrent merge attempt can never
    /// silently overwrite (and thereby strand) the first task's dialog.
    var queuedMergeRevisionConfirmations: [MergeRevisionConfirmation] = []

    /// Inline confirmation banner shown on the card whose
    /// `merge_when_ready_accepted` reply just arrived (`MergeFeedbackNotice`)
    /// — for `trunk_enqueued` the engine's optimistic `merge_queue_state`
    /// write routes the card into the Merging section in the same handler
    /// that emits the reply, so the banner typically shows on a
    /// Merging-section card, not a Review-lane one. `trunk_already_enqueued`
    /// is the same banner with different copy (already in the queue; this
    /// click did not re-submit). If the Merging section is collapsed, the
    /// banner is not visible for those actions and the 5s auto-dismiss
    /// expires unseen — acceptable for now since the section defaults to
    /// expanded. Set and auto-dismissed from `ChatViewModel+EventHandling`.
    @Published var mergeFeedbackNotice: MergeFeedbackNotice?

    /// Per-card merge failure notice, rendered on the board card and
    /// review-guide header. Correlated work errors settle only their own
    /// merge request; legacy uncorrelated errors fail all pending attempts.
    /// Cleared on retry, acceptance, confirmation presentation, or explicit
    /// dismissal. Open-revisions confirmation copy lives on the modal.
    @Published var mergeErrorNoticesByTaskID: [String: String] = [:]

    /// Dismiss a per-task merge failure notice set via
    /// `mergeErrorNoticesByTaskID`.
    func clearMergeError(for taskID: String) {
        mergeErrorNoticesByTaskID.removeValue(forKey: taskID)
    }

    // MARK: - Optimistic kanban moves

    /// Optimistic column override for a card whose drop has been accepted
    /// in the UI but not yet confirmed by the engine. `effectiveBoardColumn`
    /// consults this before falling back to the real task status, giving an
    /// instant visual response on drop.
    var optimisticColumnByTaskID: [String: WorkBoardColumnKey] = [:]
    /// Origin column for each in-flight optimistic move. Kept until the
    /// engine's `workItemUpdated` event confirms the transition (at which
    /// point it is removed without clearing the override). A `work_error`
    /// answering the card's own move or admission check, or one with no
    /// request id, bounces the card back.
    var pendingMoveOriginByTaskID: [String: WorkBoardColumnKey] = [:]
    /// Envelope id of the latest board move sent for each card.
    var boardMoveRequestIDByTaskID: [String: String] = [:]
}
