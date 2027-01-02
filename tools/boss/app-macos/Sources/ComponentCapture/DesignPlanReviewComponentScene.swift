import SwiftUI

/// Real Navigator Review, Kanban card + Merge status popover, and card detail
/// popover renders for design-plan size and scope disclosures.
@MainActor
enum DesignPlanReviewComponentScene {
    static let supportedStates = [
        "size-and-scope",
        "with-human-steps",
        "human-only",
        "size-only",
        "scope-only",
        "merge-requested",
        "stale-head",
        "card-and-merge-popover",
        "card-popover",
        "merge-confirmation-popover",
        "merge-confirmation-dialog",
        "merge-confirmation-popover-human-steps",
        "merge-confirmation-dialog-human-steps",
        "merge-repair-review",
    ]

    static let scene = ComponentCaptureScene(
        name: "design-plan-review",
        summary: "Design review surfaces for plan size and scope signoff via Merge",
        defaultSize: CGSize(width: 920, height: 760),
        states: supportedStates,
        makeView: { context in
            AnyView(makeView(state: context.state ?? "size-and-scope", size: context.size))
        }
    )

    static let sampleDesignDoc = """
    # Unified Coordinator Threads Pane

    ## Scope vs. the ask

    1. **What was asked** — "Add a product-scoped Threads pane to the macOS coordinator panel with unread indicators, thread search, and cross-device sync."
    2. **What this design solves** — Delivers a local product-scoped Threads pane in the macOS coordinator sidebar backed by SQLite thread projections, search, and unread tracking.
    3. **Scope changes**
       - **Decision S1:** Defer cross-device cloud sync out of v1 so thread state stays purely local to the engine database.
       - **Decision S2:** Reuse the existing `CoordinatorChatModel` transcript stream instead of introducing a separate per-thread socket subscription.
       - **Decision S3:** Scope thread search to thread titles and pinned summaries in v1 rather than full-transcript FTS indexing.
       - **Decision S4:** Archive idle threads after 30 days automatically instead of adding manual folder management.
    4. **Not delivered** — Cross-device sync and full-transcript FTS search, deferred per S1 and S3.

    ## Goals

    - Fast product-scoped thread switching without reloading the active coordinator session.
    """

    static let fourDecisions = [
        "Decision S1: Defer cross-device cloud sync out of v1 so thread state stays purely local to the engine database.",
        "Decision S2: Reuse the existing CoordinatorChatModel transcript stream instead of introducing a separate per-thread socket subscription.",
        "Decision S3: Scope thread search to thread titles and pinned summaries in v1 rather than full-transcript FTS indexing.",
        "Decision S4: Archive idle threads after 30 days automatically instead of adding manual folder management.",
    ]

    private static func makeSignoff(for state: String) -> WorkDesignPlanSignoff {
        let reviewedHead = "0720827462db0bccbcd08e85eda443fce60f5921"
        switch state {
        case "human-only":
            return WorkDesignPlanSignoff(
                state: .pendingMerge,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: reviewedHead,
                inScopeEntryCount: 1,
                deferredEntryCount: 0,
                estimatedChangedFiles: 2,
                estimatedChangedLines: 40,
                sizeSignoffRequired: false,
                sizeNote: nil,
                sizeSummary: "1 implementation task (~2 files, ~40 lines)",
                scopeDecisions: [],
                humanSteps: [
                    WorkDesignPlanSignoff.HumanStep(
                        title: "Create the App Store Connect app record",
                        action: "Create the app record, accept the agreements, and add the Buildkite secrets.",
                        whyRequired: "The TestFlight release pipeline ships inert without the app record and secrets.",
                        whyHuman: "Requires Apple Developer and Buildkite sign-in that a worker does not have.",
                        doneWhen: "The app record exists and all four Buildkite secrets are saved."
                    )
                ],
                approvalStatement: "Choosing Merge approves this 1-task implementation plan and 1 human task assigned to you for commit 0720827, creating those tasks once the design PR merges."
            )
        case "with-human-steps":
            return WorkDesignPlanSignoff(
                state: .pendingMerge,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: reviewedHead,
                inScopeEntryCount: 4,
                deferredEntryCount: 0,
                estimatedChangedFiles: 28,
                estimatedChangedLines: 640,
                sizeSignoffRequired: false,
                sizeNote: nil,
                sizeSummary: "4 implementation tasks (~28 files, ~640 lines)",
                scopeDecisions: [fourDecisions[0]],
                humanSteps: [
                    WorkDesignPlanSignoff.HumanStep(
                        title: "Set up TestFlight app record and Buildkite secrets",
                        action: "Create the App Store Connect app record and provisioning profile, add the four Buildkite secrets, and create the release pipeline.",
                        whyRequired: "Without these, the TestFlight release pipeline cannot sign or upload builds and ships inert.",
                        whyHuman: "Requires signing in to Apple Developer and App Store Connect and creating secrets the worker cannot access.",
                        doneWhen: "The app record, provisioning profile, four secrets, and Buildkite pipeline all exist."
                    )
                ],
                approvalStatement: "Choosing Merge approves the 1 scope decision below and this 4-task implementation plan and 1 human task assigned to you for commit 0720827, creating those tasks once the design PR merges."
            )
        case "size-only":
            return WorkDesignPlanSignoff(
                state: .pendingMerge,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: reviewedHead,
                inScopeEntryCount: 12,
                deferredEntryCount: 0,
                estimatedChangedFiles: 165,
                estimatedChangedLines: 3600,
                sizeSignoffRequired: true,
                sizeNote: "Spans SQLite storage, protocol wire types, and macOS coordinator sidebar.",
                sizeSummary: "12 implementation tasks (~165 files, ~3600 lines)",
                scopeDecisions: [],
                approvalStatement: "Choosing Merge approves this 12-task (~165 files) implementation plan for commit 0720827 and creates those tasks once the design PR merges."
            )
        case "scope-only":
            return WorkDesignPlanSignoff(
                state: .pendingMerge,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: reviewedHead,
                inScopeEntryCount: 4,
                deferredEntryCount: 1,
                estimatedChangedFiles: 48,
                estimatedChangedLines: 1120,
                sizeSignoffRequired: false,
                sizeNote: nil,
                sizeSummary: "4 implementation tasks (~48 files, ~1120 lines) + 1 deferred",
                scopeDecisions: [fourDecisions[0]],
                approvalStatement: "Choosing Merge approves the 1 scope decision below and this 4-task implementation plan for commit 0720827, creating those tasks once the design PR merges."
            )
        case "merge-requested":
            return WorkDesignPlanSignoff(
                state: .mergeRequested,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: reviewedHead,
                inScopeEntryCount: 13,
                deferredEntryCount: 0,
                estimatedChangedFiles: 190,
                estimatedChangedLines: 4200,
                sizeSignoffRequired: true,
                sizeNote: nil,
                sizeSummary: "13 implementation tasks (~190 files, ~4200 lines)",
                scopeDecisions: fourDecisions,
                approvalStatement: "Merge requested — plan size and scope disclosures are approved for commit 0720827. Tasks will be created once this commit merges."
            )
        case "stale-head":
            return WorkDesignPlanSignoff(
                state: .staleHead,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: "a91c3f288011bcde992200112233445566778899",
                inScopeEntryCount: 13,
                deferredEntryCount: 0,
                estimatedChangedFiles: 190,
                estimatedChangedLines: 4200,
                sizeSignoffRequired: true,
                sizeNote: nil,
                sizeSummary: "13 implementation tasks (~190 files, ~4200 lines)",
                scopeDecisions: fourDecisions,
                approvalStatement: "The design PR moved from reviewed commit 0720827 to a91c3f2. Previous plan signoff no longer applies; Boss is re-reviewing the updated design before Merge can approve it.",
                blocksMerge: true,
                mergeBlockedReason: "Wait for plan review on the updated design PR before merging"
            )
        default:
            return WorkDesignPlanSignoff(
                state: .pendingMerge,
                reviewedPrHeadSha: reviewedHead,
                currentPrHeadSha: reviewedHead,
                inScopeEntryCount: 13,
                deferredEntryCount: 0,
                estimatedChangedFiles: 190,
                estimatedChangedLines: 4200,
                sizeSignoffRequired: true,
                sizeNote: nil,
                sizeSummary: "13 implementation tasks (~190 files, ~4200 lines)",
                scopeDecisions: fourDecisions,
                approvalStatement: "Choosing Merge approves this 13-task (~190 files) implementation plan and the 4 scope decisions below for commit 0720827, creating those tasks once the design PR merges."
            )
        }
    }

    private static func makeFixture(state: String) -> (ChatViewModel, WorkTask, WorkProject) {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        let now = "2026-12-22T12:00:00Z"
        let repoURL = "git@github.com:spinyfin/mono.git"
        let prURL = "https://github.com/spinyfin/mono/pull/5366"
        let docPath = "tools/boss/docs/designs/unified-coordinator-threads-pane.md"
        let branch = "boss/exec_design_5366"

        let product = WorkProduct(
            id: "prod-boss", name: "Boss", slug: "boss", description: "",
            repoRemoteURL: repoURL, status: "active", createdAt: now, updatedAt: now
        )
        var project = WorkProject(
            id: "proj-threads", productID: product.id, name: "Coordinator Threads",
            slug: "coordinator-threads", description: "Product-scoped Threads pane",
            goal: "Add a product-scoped Threads pane to the macOS coordinator panel.",
            status: "active", priority: "high", createdAt: now, updatedAt: now
        )
        project.designDocPath = docPath
        project.designDocBranch = branch
        project.designDocRepoRemoteURL = repoURL

        // The human-step confirmation states show the `with-human-steps` plan
        // on the confirmation surfaces.
        let signoff = makeSignoff(for: state.hasSuffix("-human-steps") ? "with-human-steps" : state)
        var task = WorkTask(
            id: "task-design-5366",
            productID: product.id,
            projectID: project.id,
            kind: "design",
            name: "Design: Unified Coordinator Threads Pane",
            description: "Write the design document and implementation breakdown for the product-scoped Threads pane.",
            status: "in_review",
            priority: "high",
            ordinal: 0,
            prURL: prURL,
            deletedAt: nil,
            createdAt: now,
            updatedAt: now
        )
        task.shortID = 5366
        task.ciRequiredState = "success"
        task.reviewRequiredState = "approved"
        task.prMergeableState = "mergeable"
        task.aiReviewState = "reviewed_all_clear"
        task.lastReviewedSha = "0720827462db0bccbcd08e85eda443fce60f5921"
        task.designPlanSignoff = signoff

        let resolvedDoc = ResolvedDesignDoc(
            repoRemoteURL: repoURL,
            branch: branch,
            path: docPath,
            kind: .sameProduct(productID: product.id)
        )
        task.docLinkState = .resolved(
            resolved: resolvedDoc,
            workspacePath: nil,
            webURL: "https://github.com/spinyfin/mono/blob/\(branch)/\(docPath)",
            rawContentURL: "https://raw.githubusercontent.com/spinyfin/mono/\(branch)/\(docPath)"
        )

        if state == "merge-requested" {
            task.mergeQueueState = "queued"
            task.mergeIntent = WorkMergeIntent(
                status: "active",
                approvedHeadSha: "0720827462db0bccbcd08e85eda443fce60f5921"
            )
            task.mergePopoverStatus = WorkMergePopoverStatus(
                requestMerge: false,
                summary: "Merge: queued",
                detail: "Queued to merge once checks complete.\nPlan: \(signoff.sizeSummary)\n\(signoff.approvalStatement)",
                tone: "progress",
                nextActor: "boss",
                nextStep: "Waiting on Boss. Nothing is needed from you."
            )
        } else if state == "stale-head" {
            task.readyForReview = false
            task.reviewSection = .pending
            task.reviewSectionReported = true
            task.mergePopoverStatus = WorkMergePopoverStatus(
                requestMerge: false,
                summary: "Merge: plan review pending",
                detail: "Plan: \(signoff.sizeSummary)\n\(signoff.approvalStatement)",
                tone: "progress",
                nextActor: "boss",
                nextStep: "Waiting on Boss. Nothing is needed from you."
            )
        } else {
            task.readyForReview = true
            task.reviewSection = .ready
            task.reviewSectionReported = true
            task.mergePopoverStatus = WorkMergePopoverStatus(
                requestMerge: true,
                summary: "Merge: no conflicts",
                detail: "Request the merge when you are ready.\nPlan: \(signoff.sizeSummary)\n\(signoff.approvalStatement)",
                tone: "good",
                nextActor: "human",
                nextStep: "Waiting on you.",
                action: "request_merge"
            )
        }

        let reasonLabel: String
        switch state {
        case "merge-requested": reasonLabel = "Merging"
        case "stale-head": reasonLabel = "Plan review pending"
        default: reasonLabel = "Ready for review"
        }
        task.navigator = NavigatorProjection.parse([
            "version": 1,
            "root_task_id": task.id,
            "root": [
                "section": "ready",
                "sort_key": "0",
                "default_detail": "review",
                "reason": ["type": "review"],
                "reason_label": reasonLabel,
                "revisions": ["open": 0, "total": 0],
            ] as [String: Any],
        ])

        let docRef = DesignDocRef(repoRemoteURL: repoURL, path: docPath, gitRef: branch)
        model.designDocContentByRef[docRef] = .loaded(markdown: sampleDesignDoc)
        model.designDocStateByProjectID[project.id] = task.docLinkState
        model.attachmentsByTaskID[task.id] = []
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.products = [product]
        model.selectWorkProduct(product.id)
        model.applyEventForTest(.workTree(
            product: product,
            projects: [project],
            tasks: [task],
            chores: [],
            taskRuntimes: [],
            dependencies: [],
            ideas: []
        ))
        model.setWorkViewMode(.navigator)
        model.selectWorkCard(task.id)
        model.selectNavigatorRoot(task.id)
        model.navigator.tabs.insert(.review)
        model.navigator.tab = .review
        model.presentationUpdates.flush()
        return (model, task, project)
    }

    @ViewBuilder
    private static func makeView(state: String, size: CGSize) -> some View {
        let (model, task, project) = makeFixture(state: state)
        switch state {
        case "card-and-merge-popover", "merge-confirmation-popover", "merge-confirmation-popover-human-steps":
            let snapshot = WorkCardSnapshot.build(
                task: task,
                context: WorkCardSnapshotContext(
                    column: .review,
                    projectName: project.name,
                    productRepoURL: "git@github.com:spinyfin/mono.git"
                )
            )
            let confirming = state != "card-and-merge-popover"
            HStack(alignment: .top, spacing: 20) {
                WorkBoardCardItem(
                    task: task,
                    column: .review,
                    snapshot: snapshot,
                    model: model,
                    revisionHighlight: WorkBoardRevisionHighlightState(taskID: task.id, isHighlighted: false)
                )
                .frame(width: 340)
                VStack(alignment: .leading, spacing: 6) {
                    Text(confirming ? "Merge popover confirmation" : "Merge popover").font(.caption.bold())
                    if let mergeStatus = snapshot.statuses.first(where: { $0.id == .merge && !$0.summary.isEmpty }) {
                        WorkCardStatusPopoverContent(
                            status: mergeStatus,
                            mergeActions: WorkMergeActionHandlers(
                                workItemID: task.id,
                                requestMerge: {},
                                requestMergeWithConsent: { _ in },
                                designPlanSignoff: task.designPlanSignoff
                            ),
                            confirmingMergeRequest: confirming
                        )
                        .background(.background)
                        .border(.separator)
                    }
                }
                .frame(width: confirming ? 400 : 340, alignment: .leading)
            }
            .padding(20)
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
        case "merge-confirmation-dialog", "merge-confirmation-dialog-human-steps":
            // System `confirmationDialog` chrome is not painted in a
            // never-presented capture window. This is the same copy and
            // confirm title the dialog uses (`MergeWhenReadyConsent`).
            let signoff = task.designPlanSignoff
            VStack(alignment: .leading, spacing: 16) {
                Text("Merge When Ready").font(.headline)
                Text(MergeWhenReadyConsent.message(for: signoff))
                    .font(.body)
                    .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: 12) {
                    Button(MergeWhenReadyConsent.confirmTitle) {}
                    Button("Cancel", role: .cancel) {}
                }
                Divider()
                Text("Footer control that presents this dialog").font(.caption.bold())
                MergeWhenReadyControl(
                    style: .regular,
                    workItemID: task.id,
                    surface: "board_card",
                    designPlanSignoff: signoff,
                    onConfirmWithSignoff: { _ in }
                )
            }
            .padding(24)
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
        case "merge-repair-review":
            let review = WorkMergeRepairReview(
                summary: "The conflict fix needs review.",
                items: [
                    .init(file: "tools/boss/engine/work-db/src/merge_popover.rs",
                          description: "Automatic conflict fix changed merge status copy"),
                    .init(file: "tools/boss/engine/work-db/src/merge_blocking.rs",
                          description: "Conflict badge now waits on a person"),
                ],
                detail: "Accept the fix and request the merge, or request a revision describing what should change.",
                primaryConcern: "The conflict fix changed reviewed merge behaviour."
            )
            MergeRepairReviewDetail(
                review: review,
                prURL: URL(string: task.prURL ?? ""),
                actions: MergeRepairReviewActions(
                    workItemID: task.id,
                    presentConfirmation: {},
                    merge: {},
                    requestRevision: {},
                    designPlanSignoff: task.designPlanSignoff,
                    mergeWithConsent: { _ in }
                ),
                close: {}
            )
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
        case "card-popover":
            ScrollView {
                WorkCardPopoverView(model: model, task: task)
            }
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
        default:
            WorkNavigatorDetail(model: model, registry: .navigator(workspace: nil))
                .frame(width: size.width, height: size.height, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
        }
    }
}
