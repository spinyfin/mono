import AppKit
import SwiftUI

/// Quiet rendering of the engine payload path, including oversized input.
@MainActor
enum BossMergeRepairCapture {
    private static var window: NSWindow?

    static func review(count: Int, oversized: Bool = false) -> WorkMergeRepairReview {
        WorkMergeRepairReview(
            summary: "The conflict fix changed behavior in \(count) \(count == 1 ? "file" : "files") and needs your review before merging.",
            items: (0..<count).map { index in
                .init(file: oversized ? String(repeating: "long_path/", count: 100) + "file.rs" : "tools/boss/engine/work-db/src/feature_\(index).rs",
                      description: oversized ? String(repeating: "Changed which requests can resume. ", count: 100) : "Allows previously rejected requests to resume")
            },
            detail: "Compare the changed request handling with the original approval.",
            primaryConcern: "The conflict fix allows requests that the approved changes rejected."
        )
    }

    static func status(count: Int, oversized: Bool = false) -> WorkCardStatus {
        var task = WorkTask(id: "repair", productID: "fixture", projectID: nil,
                            kind: "chore", name: "Review the conflict fix", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/example/repo/pull/1",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        let review = review(count: count, oversized: oversized)
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: review, summary: "Merge: review needed", detail: (review.primaryConcern ?? review.summary) + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.", tone: "attention"
        )
        return WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
    }

    static func reviewFixPopoverStatus(
        summary: String,
        detail: String,
        tone: String,
        repairReview: WorkMergeRepairReview?
    ) -> WorkCardStatus {
        var task = WorkTask(id: "review-fix-\(summary)", productID: "fixture", projectID: nil,
                            kind: "chore", name: "Review fix merge status", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/spinyfin/mono/pull/4330",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: repairReview, summary: summary, detail: detail, tone: tone
        )
        return WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
    }

    static func legacyRecoveredStatus() -> WorkCardStatus {
        var task = WorkTask(id: "legacy", productID: "fixture", projectID: nil,
                            kind: "chore", name: "Legacy repair review", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/spinyfin/mono/pull/4494",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        let review = WorkMergeRepairReview(
            summary: "The conflict fix needs your review before merging.",
            items: [
                .init(file: "tools/boss/engine/work-db/src/merge_popover.rs",
                      description: "Changed since approval; compare the conflict fix with the approved behavior"),
                .init(file: "tools/boss/engine/work-db/src/merge_blocking.rs",
                      description: "Changed since approval; compare the conflict fix with the approved behavior"),
            ],
            detail: "",
            primaryConcern: "The approved and repaired patches are too large to compare automatically (1450000 bytes)."
        )
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: review,
            summary: "Merge: review needed",
            detail: (review.primaryConcern ?? review.summary) + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.",
            tone: "attention"
        )
        return WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
    }

    static func missingDetailStatus() -> WorkCardStatus {
        var task = WorkTask(id: "missing", productID: "fixture", projectID: nil,
                            kind: "chore", name: "Missing detail review", description: "", status: "in_review",
                            priority: "medium", ordinal: nil, prURL: "https://github.com/spinyfin/mono/pull/4494",
                            deletedAt: nil, createdAt: "", updatedAt: "")
        let concern = "Automatic merge review paused this pull request before per-file difference details were recorded, so no file list is available for this earlier result."
        let review = WorkMergeRepairReview(
            summary: "Automatic merge review paused without recorded file details.",
            items: [],
            detail: "Compare the conflict-fix commits on the pull request with the approved changes, then accept the fix and request the merge or request a revision.",
            primaryConcern: concern
        )
        task.mergePopoverStatus = WorkMergePopoverStatus(
            repairReview: review,
            summary: "Merge: review needed",
            detail: concern + "\nCompare the conflict-fix commits with the approved changes. Accept the fix and request the merge, or request a revision.",
            tone: "attention"
        )
        return WorkCardStatus.build(task: task, context: WorkCardSnapshotContext(column: .review)).first { $0.id == .merge }!
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        if CommandLine.arguments.contains("--capture-merge-review-details") {
            let detailWindow = MergeRepairReviewWindow.makeWindow(
                review: reportedReview, prURL: URL(string: "https://github.com/spinyfin/mono/pull/4502"),
                actions: MergeRepairReviewActions(workItemID: "fixture", presentConfirmation: {}, merge: {}, requestRevision: {})
            )
            capture(detailWindow, path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-merge-review-held-detail") {
            let held = WorkMergeRepairReview(
                summary: "Automatic review could not produce a usable result.",
                items: [
                    .init(file: "tools/boss/engine/work-db/src/merge_popover.rs",
                          description: "Changed since approval; compare the conflict fix with the approved behavior"),
                    .init(file: "tools/boss/engine/work-db/src/merge_blocking.rs",
                          description: "Changed since approval; compare the conflict fix with the approved behavior"),
                ],
                detail: "",
                primaryConcern: "The approved and repaired patches are too large to compare automatically (1450000 bytes). Merging is paused because the conflict fix has not been verified."
            )
            let detailWindow = MergeRepairReviewWindow.makeWindow(
                review: held, prURL: URL(string: "https://github.com/spinyfin/mono/pull/4494"),
                actions: MergeRepairReviewActions(workItemID: "fixture", presentConfirmation: {}, merge: {}, requestRevision: {})
            )
            capture(detailWindow, path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-merge-review-legacy-detail") {
            let detailWindow = MergeRepairReviewWindow.makeWindow(
                review: legacyRecoveredStatus().repairReview!,
                prURL: URL(string: "https://github.com/spinyfin/mono/pull/4494")
            )
            capture(detailWindow, path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-merge-review-missing-detail") {
            let detailWindow = MergeRepairReviewWindow.makeWindow(
                review: missingDetailStatus().repairReview!,
                prURL: URL(string: "https://github.com/spinyfin/mono/pull/4494")
            )
            capture(detailWindow, path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-review-fix-popovers") {
            let heldStatus = reviewFixPopoverStatus(
                summary: "Merge: held for review fix",
                detail: "Boss is addressing automatic review findings. Your merge request is held and will continue automatically if the fix is minor.",
                tone: "progress",
                repairReview: nil
            )
            let continuedStatus = reviewFixPopoverStatus(
                summary: "Merge: continued",
                detail: "Merge continued: the review fix was minor — Clarified the retry wording in `client.rs`.\nYou do not need to request the merge again.",
                tone: "progress",
                repairReview: nil
            )
            let significantReview = WorkMergeRepairReview(
                summary: "The review fix is too significant to continue automatically because it changed 6 files (limit is 3) and changed 448 lines (limit is 60).",
                items: [
                    .init(file: "tools/boss/engine/core/src/merge_intent_continuation.rs", description: "Changed as part of an over-threshold automatic review fix"),
                    .init(file: "tools/boss/engine/work-db/src/merge_intent_continuation.rs", description: "Modifies a public API signature or wire contract"),
                    .init(file: "tools/boss/engine/work-db/src/merge_intent_decision.rs", description: "Changed as part of an over-threshold automatic review fix"),
                    .init(file: "tools/boss/engine/work-db/src/merge_popover.rs", description: "Changed as part of an over-threshold automatic review fix"),
                ],
                detail: "The review fix changed 6 files and 448 lines across the PR.",
                primaryConcern: "The review fix changed a public API signature or contract, changed 6 files (limit is 3), and changed 448 lines (limit is 60)."
            )
            let significantStatus = reviewFixPopoverStatus(
                summary: "Merge: review needed",
                detail: (significantReview.primaryConcern ?? significantReview.summary) + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.",
                tone: "attention",
                repairReview: significantReview
            )
            let view = VStack(alignment: .leading, spacing: 16) {
                Text("Review-finding fix merge popovers").font(.title2.bold())
                HStack(alignment: .top, spacing: 16) {
                    VStack(alignment: .leading) {
                        Text("Held during review fix").font(.headline)
                        WorkCardStatusPopoverContent(status: heldStatus)
                    }
                    VStack(alignment: .leading) {
                        Text("Minor fix continued").font(.headline)
                        WorkCardStatusPopoverContent(status: continuedStatus)
                    }
                    VStack(alignment: .leading) {
                        Text("Significant fix needs review (PR #4330)").font(.headline)
                        WorkCardStatusPopoverContent(status: significantStatus)
                    }
                }
            }.padding(20)
            let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1260, height: 420),
                                         styleMask: [.titled], backing: .buffered, defer: false)
            captureWindow.title = "Boss [agent capture]"
            captureWindow.contentView = NSHostingView(rootView: view)
            capture(captureWindow, path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-merge-review-live") {
            captureFromLiveIsolatedEngine(path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-conflict-file-enrichment") {
            let recoveredAfter = WorkMergeRepairReview(
                summary: "The automatic conflict repair needs your review before merging.",
                items: [
                    .init(
                        file: "tools/boss/engine/work-db/src/merge_popover.rs",
                        description: "Conflicted during automatic rebase; compare the resolved file with the approved changes"
                    )
                ],
                detail: "The repair changed behavior. These files had merge conflicts during the automatic repair. Compare the resolved files with the approved changes, then accept the fix and request the merge or request a revision.",
                primaryConcern: "The repair changed behavior."
            )
            let recoveredBefore = WorkMergeRepairReview(
                summary: "The automatic conflict repair needs your review before merging.",
                items: recoveredAfter.items,
                detail: "Automatic merge review paused before per-file review notes were recorded. These files had merge conflicts during the automatic repair. Compare the resolved files with the approved changes, then accept the fix and request the merge or request a revision.",
                primaryConcern: "Automatic merge review paused before per-file review notes were recorded. These files had merge conflicts during the automatic repair."
            )
            let reviewFixAfter = WorkMergeRepairReview(
                summary: "Automatic merge review paused without recorded file details.",
                items: [],
                detail: "Automatic merge review paused this pull request before per-file difference details were recorded, so no file list is available for this earlier result. Compare the conflict-fix commits on the pull request with the approved changes, then accept the fix and request the merge or request a revision.",
                primaryConcern: "Automatic merge review paused this pull request before per-file difference details were recorded, so no file list is available for this earlier result."
            )
            let reviewFixBefore = WorkMergeRepairReview(
                summary: "The automatic conflict repair needs your review before merging.",
                items: [
                    .init(
                        file: "stale_conflict.rs",
                        description: "Conflicted during automatic rebase; compare the resolved file with the approved changes"
                    )
                ],
                detail: "Automatic merge review paused before per-file review notes were recorded. These files had merge conflicts during the automatic repair. Compare the resolved files with the approved changes, then accept the fix and request the merge or request a revision.",
                primaryConcern: "Automatic merge review paused before per-file review notes were recorded. These files had merge conflicts during the automatic repair."
            )
            let view = VStack(alignment: .leading, spacing: 16) {
                Text("Conflict-file enrichment follow-up").font(.title2.bold())
                HStack(alignment: .top, spacing: 16) {
                    VStack(alignment: .leading) {
                        Text("Before: recovered concern replaced").font(.headline)
                        WorkCardStatusPopoverContent(status: reviewFixPopoverStatus(
                            summary: "Merge: review needed",
                            detail: (recoveredBefore.primaryConcern ?? recoveredBefore.summary)
                                + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.",
                            tone: "attention",
                            repairReview: recoveredBefore
                        ))
                    }
                    VStack(alignment: .leading) {
                        Text("After: recovered concern kept").font(.headline)
                        WorkCardStatusPopoverContent(status: reviewFixPopoverStatus(
                            summary: "Merge: review needed",
                            detail: (recoveredAfter.primaryConcern ?? recoveredAfter.summary)
                                + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.",
                            tone: "attention",
                            repairReview: recoveredAfter
                        ))
                    }
                    VStack(alignment: .leading) {
                        Text("Before: review-fix mislabeled").font(.headline)
                        WorkCardStatusPopoverContent(status: reviewFixPopoverStatus(
                            summary: "Merge: review needed",
                            detail: (reviewFixBefore.primaryConcern ?? reviewFixBefore.summary)
                                + "\nInspect the file differences below. Accept the fix and request the merge, or request a revision.",
                            tone: "attention",
                            repairReview: reviewFixBefore
                        ))
                    }
                    VStack(alignment: .leading) {
                        Text("After: review-fix keeps its kind").font(.headline)
                        WorkCardStatusPopoverContent(status: reviewFixPopoverStatus(
                            summary: "Merge: review needed",
                            detail: (reviewFixAfter.primaryConcern ?? reviewFixAfter.summary)
                                + "\nCompare the updated commits with the approved changes. Accept the fix and request the merge, or request a revision.",
                            tone: "attention",
                            repairReview: reviewFixAfter
                        ))
                    }
                }
            }.padding(20)
            let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1480, height: 520),
                                         styleMask: [.titled], backing: .buffered, defer: false)
            captureWindow.title = "Boss [agent capture]"
            captureWindow.contentView = NSHostingView(rootView: view)
            capture(captureWindow, path: path)
            return
        }
        if CommandLine.arguments.contains("--capture-merge-review-variants") {
            let variantsView = VStack(alignment: .leading, spacing: 16) {
                Text("Merge review popovers: structured, legacy recovered, and missing detail").font(.title2.bold())
                HStack(alignment: .top, spacing: 16) {
                    VStack(alignment: .leading) {
                        Text("Structured review").font(.headline)
                        WorkCardStatusPopoverContent(status: status(count: 2))
                    }
                    VStack(alignment: .leading) {
                        Text("Legacy pre-4542 recovered").font(.headline)
                        WorkCardStatusPopoverContent(status: legacyRecoveredStatus())
                    }
                    VStack(alignment: .leading) {
                        Text("Missing per-file detail").font(.headline)
                        WorkCardStatusPopoverContent(status: missingDetailStatus())
                    }
                }
            }.padding(20)
            let variantsWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1120, height: 460),
                                          styleMask: [.titled], backing: .buffered, defer: false)
            variantsWindow.title = "Boss [agent capture]"
            variantsWindow.contentView = NSHostingView(rootView: variantsView)
            capture(variantsWindow, path: path)
            return
        }
        let view = VStack(alignment: .leading, spacing: 16) {
            Text("Conflict fix review popovers").font(.title2.bold())
            HStack(alignment: .top, spacing: 16) {
                ForEach([1, 5, 20], id: \.self) { count in
                    VStack(alignment: .leading) {
                        Text("\(count) \(count == 1 ? "file" : "files")").font(.headline)
                        WorkCardStatusPopoverContent(status: status(count: count))
                    }
                }
                VStack(alignment: .leading) {
                    Text("Oversized single item").font(.headline)
                    WorkCardStatusPopoverContent(status: status(count: 1, oversized: true))
                }
            }
        }.padding(20)
        let captureWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1400, height: 520),
                                     styleMask: [.titled], backing: .buffered, defer: false)
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        capture(captureWindow, path: path)
    }

    static var reportedReview: WorkMergeRepairReview {
        let paths = ["tools/boss/protocol/src/types/task.rs", "tools/boss/app-macos/Sources/Models.swift",
                     "tools/boss/app-macos/Sources/WorkCardStatus.swift", "tools/boss/engine/work-db/src/merge_popover.rs",
                     "tools/boss/engine/work-db/src/merge_popover_tests.rs", "tools/boss/engine/merge-intent-review/src/omitted_patch_tests.rs"]
        let descriptions = ["Retains `repair_review` on `MergePopoverStatus`",
                            "Keeps decoding the structured repair-review payload",
                            "Keeps structured review presentation on merge icons",
                            "Keeps populating structured repair-review details",
                            "Retains coverage for structured review payloads",
                            "Retains tests that expect structured repair reviews"]
        return WorkMergeRepairReview(
            summary: "The conflict fix retained structured repair reviews.",
            items: zip(paths, descriptions).map { .init(file: $0.0, description: $0.1) },
            detail: "Check whether retaining `repair_review` on `MergePopoverStatus` and its rendering in `WorkCardStatus.swift` is intended before accepting the conflict fix.",
            primaryConcern: "The conflict fix kept main’s repair review field and rendering, which this PR removed."
        )
    }

    private static func captureFromLiveIsolatedEngine(path: String) {
        let defaults = UserDefaults(suiteName: "MergeRepairLiveCapture.\(UUID().uuidString)")!
        let model = ChatViewModel(paths: BossEnginePaths.production(), defaults: defaults)
        model.setNavigationMode(.work, refreshWorkOnEntry: true)
        model.engine.start()
        Task { @MainActor in
            let deadline = Date().addingTimeInterval(20)
            while model.choresByProductID.values.flatMap({ $0 }).count < 3, Date() < deadline {
                if let firstProduct = model.products.first?.id, model.selectedWorkProductID != firstProduct {
                    model.selectedWorkProductID = firstProduct
                }
                try? await Task.sleep(for: .milliseconds(100))
            }
            let cards = model.choresByProductID.values.flatMap { $0 }.sorted { $0.name < $1.name }
            guard !cards.isEmpty else {
                fputs("merge repair live capture failed: isolated engine returned no seeded cards\n", stderr)
                exit(1)
            }
            let liveView = VStack(alignment: .leading, spacing: 16) {
                Text("Isolated engine live merge review popovers").font(.title2.bold())
                HStack(alignment: .top, spacing: 16) {
                    ForEach(cards, id: \.id) { card in
                        let mergeStatus = WorkCardStatus.build(
                            task: card,
                            context: WorkCardSnapshotContext(column: .review)
                        ).first { $0.id == .merge }!
                        VStack(alignment: .leading, spacing: 6) {
                            Text(card.name).font(.headline)
                            WorkCardStatusPopoverContent(
                                status: mergeStatus,
                                repairReviewActions: model.repairReviewActions(for: card)
                            )
                        }
                    }
                }
            }.padding(20)
            let liveWindow = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1120, height: 480),
                                      styleMask: [.titled], backing: .buffered, defer: false)
            liveWindow.title = "Boss [agent capture]"
            liveWindow.contentView = NSHostingView(rootView: liveView)
            window = liveWindow
            try? await Task.sleep(for: .milliseconds(300))
            do {
                try BossWindowCapture.captureWindow(liveWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("merge repair live capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func capture(_ captureWindow: NSWindow, path: String) {
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("merge repair capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
