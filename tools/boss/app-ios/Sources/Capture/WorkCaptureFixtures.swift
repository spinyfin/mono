// Fixtures never ship to a physical device. macOS is included for unit tests.
#if targetEnvironment(simulator) || os(macOS)
import BossClientKit
import BossClientProtocol
import CoreGraphics
import Foundation
import GRPCCore
import ImageIO
import Synchronization
import UniformTypeIdentifiers

enum FixtureScreenshotMode: Equatable {
    case none
    case one
    case pair
    case many
    case scrolling
    case loading
    case failed
    case imageLoading
    case imageFailed
    case removed
}

/// Canned read-only board data for Simulator screenshots: no network calls.
struct FixtureBoardTransport: BoardTransport {
    enum MergeBehavior: Sendable {
        case unimplemented
        case hold
        case refused
        case connectionLost
    }

    enum AnswerBehavior: Sendable {
        case unimplemented
        case accepted
        case hold
        case refused
        case connectionLost
        case alreadyAnswered
        case noLongerOpen
    }

    var capabilities: [String] = [
        BoardCapabilities.reviewGuide,
        BoardCapabilities.mergeWhenReady,
        BoardCapabilities.ownerQuestions,
        BoardCapabilities.answerOwnerQuestions,
        BoardCapabilities.workItemDocument,
    ]
    var mergeBehavior: MergeBehavior = .unimplemented
    var answerBehavior: AnswerBehavior = .unimplemented
    var screenshotMode: FixtureScreenshotMode = .none

    func mergeWhenReady(
        workItemID: String,
        clientRequestID: String,
        expectedHeadSHA: String,
        designPlanConsent: Boss_Client_V1_DesignPlanMergeConsent?
    ) async throws -> Boss_Client_V1_MergeWhenReadyResponse {
        let _ = (workItemID, clientRequestID, expectedHeadSHA, designPlanConsent)
        switch mergeBehavior {
        case .unimplemented:
            throw RPCError(code: .unimplemented, message: "merge-when-ready/1 is not available")
        case .hold:
            try await Task.sleep(for: .seconds(3600))
            throw RPCError(code: .cancelled, message: "cancelled")
        case .refused:
            var response = Boss_Client_V1_MergeWhenReadyResponse()
            response.outcome = .refused
            response.refusalReason = .checksFailing
            response.detail = "Required checks are failing; fix them before merging."
            return response
        case .connectionLost:
            throw RPCError(code: .unavailable, message: "connection lost before reply")
        }
    }

    func answerOwnerQuestion(
        questionID: String,
        answer: Boss_Client_V1_OwnerQuestionAnswer
    ) async throws -> Boss_Client_V1_AnswerOwnerQuestionResponse {
        let _ = (questionID, answer)
        switch answerBehavior {
        case .unimplemented:
            throw RPCError(code: .unimplemented, message: "answer-owner-questions/1 is not available")
        case .hold:
            try await Task.sleep(for: .seconds(3600))
            throw RPCError(code: .cancelled, message: "cancelled")
        case .refused:
            var response = Boss_Client_V1_AnswerOwnerQuestionResponse()
            response.questionID = questionID
            response.outcome = .refused
            response.detail = "That answer is not valid for this question."
            return response
        case .connectionLost:
            throw RPCError(code: .unavailable, message: "connection lost before reply")
        case .alreadyAnswered:
            var response = Boss_Client_V1_AnswerOwnerQuestionResponse()
            response.questionID = questionID
            response.outcome = .alreadyAnswered
            response.recordedAnswer = answer
            return response
        case .noLongerOpen:
            var response = Boss_Client_V1_AnswerOwnerQuestionResponse()
            response.questionID = questionID
            response.outcome = .noLongerOpen
            response.detail = "This question is no longer open."
            return response
        case .accepted:
            var response = Boss_Client_V1_AnswerOwnerQuestionResponse()
            response.questionID = questionID
            response.outcome = .accepted
            response.recordedAnswer = answer
            return response
        }
    }

    var scene: SimulatorCapture.Scene = .tabsReady
    private final class FlagBox: Sendable {
        let value = Mutex(false)
    }
    private let resolvedQuestionFlag = FlagBox()

    var changesHeadAfterLoad = false

    static var fixtureProducts: [Boss_Client_V1_ProductSummary] {
        var mono = Boss_Client_V1_ProductSummary()
        mono.productID = "prod-mono"
        mono.name = "mono"
        mono.slug = "mono"
        return [mono]
    }

    func chatNavigatorCards(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) async throws -> [Boss_Client_V1_NavigatorCard] {
        captureCards(productID: productID)
            .filter { sections.isEmpty || sections.contains($0.section) }
    }

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        NavigatorStreamStore(projection: NavigatorProjection()) { _, deliver in
            var cursor = Boss_Client_V1_Cursor()
            cursor.epochID = "fixture-nav"
            cursor.seq = 1

            var snapshot = Boss_Client_V1_NavigatorSnapshot()
            snapshot.cards = captureCards(productID: productID)
                .filter { sections.isEmpty || sections.contains($0.section) }

            var first = Boss_Client_V1_NavigatorFrame()
            first.cursor = cursor
            first.body = .snapshot(snapshot)

            var second = Boss_Client_V1_NavigatorFrame()
            second.cursor = cursor
            second.body = .caughtUp(Boss_Client_V1_CaughtUp())

            if await deliver(first) {
                _ = await deliver(second)
            }
            if scene == .questionResolved, sections.contains(.needsAttention) {
                try? await Task.sleep(for: .milliseconds(650))
                resolvedQuestionFlag.value.withLock { $0 = true }
                var resolvedCard = Self.questionCards(productID: productID)
                    .first(where: { $0.rootID == Self.questionResolvedRootID })!
                resolvedCard.section = .ready
                resolvedCard.sortKey = "0-0001"
                resolvedCard.reasonLabel = "Ready to merge"
                resolvedCard.ownerQuestions = []
                var deltaCursor = Boss_Client_V1_Cursor()
                deltaCursor.epochID = "fixture-nav"
                deltaCursor.seq = 2
                var delta = Boss_Client_V1_NavigatorDelta()
                delta.baseSeq = 1
                delta.upsertedCards = [resolvedCard]
                var frame = Boss_Client_V1_NavigatorFrame()
                frame.cursor = deltaCursor
                frame.body = .delta(delta)
                _ = await deliver(frame)
            }
            if changesHeadAfterLoad {
                // The detail response remains on the head the person opened.
                try await Task.sleep(for: .seconds(1))
                for index in snapshot.cards.indices where snapshot.cards[index].rootID == Self.readyGuideRootID {
                    snapshot.cards[index].merge.prHeadSha = "updated-commit"
                }
                cursor.seq = 2
                first.cursor = cursor
                first.body = .snapshot(snapshot)
                _ = await deliver(first)
            }
            try await Task.sleep(for: .seconds(3600))
        }
    }

    func captureCards(productID: String) -> [Boss_Client_V1_NavigatorCard] {
        var cards = Self.fixtureCards(productID: productID)
        let includeQuestions = capabilities.contains(BoardCapabilities.ownerQuestions)
        switch scene {
        case .reviewBothSections:
            cards = Array(Self.questionCards(productID: productID).prefix(2)) + cards
        case .reviewQuestionsOnly:
            cards = Array(Self.questionCards(productID: productID).prefix(4))
        case .reviewEmpty:
            cards = []
        case .reviewReadyOnly, .reviewNoCapability:
            break
        case .questionYesNo, .questionYesNoWait, .questionMultipleChoice, .questionPerItemChoice,
            .questionPerItemComplete, .questionCreatePrereq, .questionLinkPrereq, .questionPreparing,
            .questionResolved, .questionConfirmation, .questionSending, .questionFailed,
            .questionConnectionLost, .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff,
            .workDetailQuestionOpen:
            cards = Self.questionCards(productID: productID) + cards
        case .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded,
            .questionStuckPlanFindings:
            cards = [Self.stuckPlanCard(productID: productID)] + cards
        default:
            break
        }
        if !includeQuestions {
            cards = cards.compactMap { card in
                if card.section == .needsAttention { return nil }
                var copy = card
                copy.ownerQuestions = []
                return copy
            }
        }
        if [.tabsMerging, .mergingSingle].contains(scene) {
            guard var queued = cards.first(where: { $0.rootID == Self.mergeInProgressRootID }) else { return cards }
            cards = cards.map { card in
                var card = card
                if card.rootID == Self.mergeInProgressRootID { card.sortKey = "0002" }
                return card
            }
            queued.rootID = "task-queued"
            queued.shortID = 42
            queued.title = "Keep queue ordering in sync"
            queued.merge.state = .inQueue
            queued.mergeReadiness = "Merge: in queue"
            queued.merge.detail = "Queued at position 1 on main."
            queued.sortKey = "0001"
            var repair = queued
            repair.rootID = "task-repair"
            repair.shortID = 43
            repair.title = "Repair failing checks automatically"
            repair.section = .working
            repair.merge.state = .waiting
            repair.mergeReadiness = "Merge: repairing checks"
            repair.merge.detail = "Boss is repairing failing checks."
            repair.sortKey = "0003"
            var activity = Boss_Client_V1_NavigatorActivity()
            activity.label = "Fixing CI"
            repair.activities = [activity]
            cards += [queued, repair]
            if scene == .mergingSingle { return [queued] }
        }
        if scene == .mergingEmpty {
            cards = cards.filter { ![.requested, .waiting, .inQueue, .merged].contains($0.merge.state) }
        }
        if !capabilities.contains(BoardCapabilities.mergeWhenReady) {
            cards = cards.map { card in
                var card = card
                card.clearMerge()
                return card
            }
        }
        return cards
    }

    private static let longScopeDecisions = [
        "Decision S1: Keep the phone flow inside the existing work-item detail sheet instead of adding a second navigation destination, so the owner can read the brief, guide and plan disclosures without losing context.",
        "Decision S2: Reuse the engine's pinned plan approval check rather than introducing a phone-specific approval record, so a Mac merge and an iPhone merge authorize exactly the same proposal and head.",
        "Decision S3: Send the disclosures only on the unary work-item detail response, leaving them out of the navigator stream so long scope decisions do not inflate every board update.",
        "Decision S4: Capture the proposal, pull request and reviewed head when the confirmation opens, then send that captured copy even if the live board changes while the alert is up.",
        "Decision S5: Let the engine refuse a stale or mismatched consent instead of trying to merge and repair, so the phone reloads the current disclosures and asks the owner to review them again.",
        "Decision S6: Keep the confirmation short because the full decisions are already numbered in the scrolling sheet; the alert states the plan size, decision count and what Merge approves.",
        "Decision S7: Leave revision requests, deletion signoff and plan editorial review on their existing surfaces, keeping this change focused on reviewing and approving plan disclosures by merging.",
        "Decision S8: Use the same state vocabulary as the Mac app for pending merge, merge requested, stale head and approved, so both clients describe one engine-owned lifecycle.",
        "Decision S9: Preserve the older-client refusal path by treating a request without consent as unable to approve a pending plan, while ordinary PRs keep their existing behavior.",
        "Decision S10: Cover the new wire fields, engine admission and captured-consent path with hermetic tests, then attach light and dark iPhone captures with representative fixture data.",
    ]

    private static func designPlanSignoff(
        state: Boss_Client_V1_DesignPlanMergeSignoffState,
        head: String,
        sizeSummary: String,
        sizeNote: String?,
        decisions: [String],
        approvalStatement: String
    ) -> Boss_Client_V1_DesignPlanMergeSignoff {
        var signoff = Boss_Client_V1_DesignPlanMergeSignoff()
        signoff.state = state
        signoff.proposalID = "prp_fixture_plan"
        signoff.reviewedPrURL = "https://github.com/spinyfin/mono/pull/1470"
        signoff.reviewedPrHeadSha = head
        signoff.currentPrHeadSha = state == .staleHead ? "b2c3d4e5f6a1" : head
        signoff.inScopeEntryCount = 12
        signoff.deferredEntryCount = 2
        signoff.estimatedChangedFiles = 31
        signoff.estimatedChangedLines = 840
        signoff.sizeSignoffRequired = true
        if let sizeNote {
            signoff.sizeNote = sizeNote
        }
        signoff.sizeSummary = sizeSummary
        signoff.scopeDecisions = decisions
        signoff.approvalStatement = approvalStatement
        signoff.blocksMerge = state == .staleHead
        if state == .staleHead {
            signoff.mergeBlockedReason = "This design’s plan is being re-checked on the new commit; wait for the review to finish before merging."
        }
        return signoff
    }

    static func designPlanSignoff(for scene: SimulatorCapture.Scene) -> Boss_Client_V1_DesignPlanMergeSignoff? {
        switch scene {
        case .workDetailPlanDecisions, .workDetailPlanConfirmation:
            return designPlanSignoff(
                state: .pendingMerge,
                head: "a1b2c3d4e5f6",
                sizeSummary: "12 implementation tasks (~31 files, ~840 lines) + 2 deferred",
                sizeNote: "The plan is larger than one capability; review the sizing note before approving it.",
                decisions: longScopeDecisions,
                approvalStatement: "Choosing Merge approves this 12-task (~31 files) implementation plan and the 10 scope decisions below for commit a1b2c3d, creating those tasks once the design PR merges."
            )
        case .workDetailPlanSizeOnly:
            return designPlanSignoff(
                state: .pendingMerge,
                head: "a1b2c3d4e5f6",
                sizeSummary: "12 implementation tasks (~31 files, ~840 lines) + 2 deferred",
                sizeNote: "The plan is larger than one capability; review the sizing note before approving it.",
                decisions: [],
                approvalStatement: "Choosing Merge approves this 12-task (~31 files) implementation plan for commit a1b2c3d and creates those tasks once the design PR merges."
            )
        case .workDetailPlanStale:
            return designPlanSignoff(
                state: .staleHead,
                head: "a1b2c3d4e5f6",
                sizeSummary: "12 implementation tasks (~31 files, ~840 lines) + 2 deferred",
                sizeNote: nil,
                decisions: longScopeDecisions,
                approvalStatement: "The design PR moved from reviewed commit a1b2c3d to b2c3d4e. Previous plan signoff no longer applies; Boss is re-reviewing the updated design before Merge can approve it."
            )
        case .workDetailPlanMergeRequested:
            return designPlanSignoff(
                state: .mergeRequested,
                head: "a1b2c3d4e5f6",
                sizeSummary: "12 implementation tasks (~31 files, ~840 lines) + 2 deferred",
                sizeNote: nil,
                decisions: longScopeDecisions,
                approvalStatement: "Merge requested — plan size and scope disclosures are approved for commit a1b2c3d. Tasks will be created once this commit merges."
            )
        default:
            return nil
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        let allCards =
            Self.questionCards(productID: "prod-mono") + [Self.stuckPlanCard(productID: "prod-mono")]
            + Self.fixtureCards(productID: "prod-mono")
        guard let card = allCards.first(where: { $0.rootID == workItemID }) else {
            throw RPCError(code: .notFound, message: "Work item not found.")
        }
        var item = Boss_Client_V1_WorkItem()
        item.workItemID = card.rootID
        item.rootID = card.rootID
        item.productID = card.productID
        item.title = card.title
        item.shortID = card.shortID
        item.status = card.section == .ready ? "in_review" : (card.section == .needsAttention ? "blocked" : "active")
        item.card = card
        item.descriptionMarkdown = """
            ## Summary

            Read-only fixture brief for **\(card.title)**.

            - Streams live card updates from `BoardService.WatchNavigator`.
            - Opens the pull request in Safari when available.
            """
        if capabilities.contains(BoardCapabilities.ownerQuestions) {
            let isResolved = scene == .questionResolved
                && workItemID == Self.questionResolvedRootID
                && resolvedQuestionFlag.value.withLock { $0 }
            if !isResolved {
                item.ownerQuestions = Self.fullQuestions(for: workItemID)
            } else {
                item.status = "in_review"
                item.card.section = .ready
                item.card.reasonLabel = "Ready to merge"
                item.card.ownerQuestions = []
            }
        }
        if let summary = Self.summary(for: workItemID) {
            item.reviewGuide = summary
        }
        item.screenshotsAvailable = screenshotMode != .none
        if let path = Self.documentPath(for: workItemID) {
            var document = Boss_Client_V1_WorkItemDocument()
            document.path = path
            item.document = document
        }
        if let reason = Self.guideAbsenceReason(for: workItemID) {
            item.reviewGuideAbsenceReason = reason
        }
        if let signoff = Self.designPlanSignoff(for: scene) {
            item.designPlanSignoff = signoff
            switch scene {
            case .workDetailPlanMergeRequested:
                item.card.merge.state = .requested
                item.card.merge.canMerge = false
                item.card.merge.detail = "Merge requested; Boss is checking merge readiness."
            case .workDetailPlanStale:
                item.card.merge.state = .none
                item.card.merge.canMerge = false
                item.card.merge.refusalReason = .planApprovalRequired
                item.card.merge.refusalDetail = signoff.mergeBlockedReason
            default:
                break
            }
        }
        return item
    }

    func hasCapability(_ name: String) async -> Bool {
        capabilities.contains(name)
    }

    func getReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
        let _ = onOpen
        var response = Boss_Client_V1_GetReviewGuideResponse()
        guard let guide = Self.guide(for: workItemID) else {
            response.state = .none
            return response
        }
        response.state = .ready
        response.guide = guide
        if workItemID == Self.readyGuideRootID {
            var findings = Boss_Client_V1_ReviewGuideFindings()
            findings.statusText = "Updated for a revision at 1dbb486ba5b91ab70d3712f7061154341073018e — 1 finding: 0 fixed on PR, 0 in progress, 1 open"
            response.findings = findings
        }
        return response
    }

    func listWorkItemScreenshots(workItemID: String) async throws -> Boss_Client_V1_ListWorkItemScreenshotsResponse {
        var response = Boss_Client_V1_ListWorkItemScreenshotsResponse()
        response.rootID = workItemID
        response.currentRevisionSeq = 0
        switch screenshotMode {
        case .none:
            response.screenshots = []
        case .one:
            response.screenshots = [Self.screenshot("one-shot", caption: "Settings appearance", seed: 0.1)]
        case .pair:
            // Engine order is intentionally after-then-before; both apps must
            // arrange the explicit pair before-then-after.
            response.screenshots = [
                Self.screenshot("pair-after", caption: "Settings, after the fix", seed: 0.62),
                Self.screenshot("pair-before", caption: "Settings, before the fix", seed: 0.12),
            ]
        case .many:
            response.currentRevisionSeq = 2
            response.screenshots = [
                Self.screenshot("many-wide-after", caption: "Wide layout, after the fix", workItemID: "fixture-revision-2", revisionSeq: 2, seed: 0.65),
                Self.screenshot("many-empty", caption: "Empty state", workItemID: "fixture-revision-2", revisionSeq: 2, seed: 0.3),
                Self.screenshot("many-wide-before", caption: "Wide layout, before the fix", seed: 0.15),
                Self.screenshot("many-narrow-after", caption: "Narrow layout, after the fix", workItemID: "fixture-revision-2", revisionSeq: 2, seed: 0.75),
                Self.screenshot("many-narrow-before", caption: "Narrow layout, before the fix", seed: 0.2),
                Self.screenshot("many-dark", caption: "Dark appearance", workItemID: "fixture-revision-2", revisionSeq: 2, seed: 0.45),
                Self.screenshot("many-large-text", caption: "Large text", workItemID: "fixture-revision-1", revisionSeq: 1, seed: 0.55),
                Self.screenshot("many-detail", caption: "Detail row", workItemID: "fixture-revision-2", revisionSeq: 2, seed: 0.85),
            ]
        case .scrolling:
            response.currentRevisionSeq = 1
            response.screenshots = (0..<96).map { index in
                let fromRevision = index % 4 == 0
                var shot = Self.screenshot(
                    "scroll-\(index)",
                    caption: "Evidence \(index + 1)",
                    workItemID: fromRevision ? "fixture-revision-1" : "fixture-root",
                    revisionSeq: fromRevision ? 1 : nil,
                    seed: Double(index % 12) / 12.0
                )
                shot.mediaType = "jpeg"
                shot.pixelWidth = 10_000
                shot.pixelHeight = 10_000
                shot.byteLen = UInt64(Self.fullSizeScrollByteCount(index: index))
                shot.sourceName = "scroll-\(index).jpg"
                return shot
            }
        case .loading:
            try await Task.sleep(for: .seconds(3600))
            response.screenshots = []
        case .failed:
            throw RPCError(code: .unavailable, message: "Screenshot fixture is offline.")
        case .imageLoading:
            response.screenshots = [
                Self.screenshot("img-loading-1", caption: "Settings preview", seed: 0.2),
                Self.screenshot("img-loading-2", caption: "Detail row", seed: 0.6),
            ]
        case .imageFailed:
            response.screenshots = [
                Self.screenshot("img-failed-1", caption: "Settings preview", seed: 0.2),
                Self.screenshot("img-failed-2", caption: "Detail row", seed: 0.6),
            ]
        case .removed:
            response.screenshots = [
                Self.screenshot(
                    "removed-shot",
                    caption: "Old settings render",
                    reclaimedAt: "1767225600",
                    seed: 0.1
                )
            ]
        }
        for index in response.screenshots.indices where response.screenshots[index].workItemID == "fixture-root" {
            response.screenshots[index].workItemID = workItemID
        }
        return response
    }

    func workItemScreenshotData(workItemID: String, screenshotID: String) async throws -> Data {
        switch screenshotMode {
        case .none:
            throw RPCError(code: .notFound, message: "No screenshot fixture.")
        case .one:
            return Self.screenshotPNG(seed: 0.1)
        case .pair:
            return Self.screenshotPNG(seed: screenshotID == "pair-before" ? 0.12 : 0.62)
        case .many:
            let seeds = [
                "many-wide-after": 0.65, "many-empty": 0.3, "many-wide-before": 0.15,
                "many-narrow-after": 0.75, "many-narrow-before": 0.2, "many-dark": 0.45,
                "many-large-text": 0.55, "many-detail": 0.85,
            ]
            guard let seed = seeds[screenshotID] else {
                throw RPCError(code: .notFound, message: "No screenshot fixture.")
            }
            return Self.screenshotPNG(seed: seed)
        case .scrolling:
            let index = Int(screenshotID.split(separator: "-").last ?? "") ?? 0
            return Self.fullSizeScrollData(index: index)
        case .loading, .imageLoading:
            try await Task.sleep(for: .seconds(3600))
            return Data()
        case .failed:
            throw RPCError(code: .unavailable, message: "Screenshot fixture is offline.")
        case .imageFailed:
            throw RPCError(code: .internalError, message: "Could not read screenshot bytes.")
        case .removed:
            throw RPCError(code: .failedPrecondition, message: "This screenshot was removed by retention.")
        }
    }

    private static func screenshot(
        _ id: String,
        caption: String,
        workItemID: String = "fixture-root",
        revisionSeq: UInt64? = nil,
        reclaimedAt: String? = nil,
        seed: Double
    ) -> Boss_Client_V1_WorkItemScreenshot {
        var screenshot = Boss_Client_V1_WorkItemScreenshot()
        screenshot.screenshotID = id
        screenshot.executionID = "fixture-execution"
        screenshot.workItemID = workItemID
        screenshot.caption = caption
        screenshot.mediaType = "png"
        screenshot.pixelWidth = 900
        screenshot.pixelHeight = 1600
        screenshot.byteLen = 120_000
        screenshot.sourceName = "\(id).png"
        screenshot.createdAt = "1767225600"
        if let reclaimedAt { screenshot.reclaimedAt = reclaimedAt }
        if let revisionSeq { screenshot.revisionSeq = revisionSeq }
        return screenshot
    }

    /// A real 10,000 × 10,000 JPEG whose compressed form is just under the
    /// 8 MiB attachment cap. The template is rendered once; each fetch gets
    /// its own mutable copy with a distinct JPEG comment so the cache cannot
    /// accidentally share the compressed bytes.
    private static let fullSizeScrollJPEG: Data = loadFullSizeScrollJPEG()

    private static func loadFullSizeScrollJPEG() -> Data {
        let cacheDirectory = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
        let cacheURL = cacheDirectory.appendingPathComponent("work-scroll-fixture-10000x10000-q58.jpg")
        if let cached = try? Data(contentsOf: cacheURL), !cached.isEmpty {
            return cached
        }
        let generated = makeFullSizeScrollJPEG()
        try? generated.write(to: cacheURL, options: .atomic)
        return generated
    }

    private static func fullSizeScrollData(index: Int) -> Data {
        guard fullSizeScrollJPEG.count >= 2 else { return fullSizeScrollJPEG }
        let comment = fullSizeScrollComment(index: index)
        var data = Data()
        data.reserveCapacity(fullSizeScrollJPEG.count + comment.count)
        data.append(fullSizeScrollJPEG)
        data.insert(contentsOf: comment, at: data.count - 2)
        return data
    }

    private static func fullSizeScrollByteCount(index: Int) -> Int {
        fullSizeScrollJPEG.count + fullSizeScrollComment(index: index).count
    }

    private static func fullSizeScrollComment(index: Int) -> Data {
        let text = "boss-scroll-\(index)"
        let length = text.utf8.count + 2
        var comment = Data([0xFF, 0xFE, UInt8((length >> 8) & 0xFF), UInt8(length & 0xFF)])
        comment.append(contentsOf: text.utf8)
        return comment
    }

    private static func makeFullSizeScrollJPEG() -> Data {
        let width = 10_000
        let height = 10_000
        let noiseWidth = 1_750
        let noiseHeight = 4_000
        guard let context = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            return Data()
        }

        context.setFillColor(CGColor(red: 0.92, green: 0.93, blue: 0.96, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))

        var randomState: UInt64 = 0x1234_5678_9ABC_DEF0
        func nextRandom() -> UInt64 {
            randomState ^= randomState << 13
            randomState ^= randomState >> 7
            randomState ^= randomState << 17
            return randomState
        }

        var pixels = [UInt8](repeating: 255, count: noiseWidth * noiseHeight * 4)
        for index in stride(from: 0, to: pixels.count, by: 4) {
            let value = UInt8(truncatingIfNeeded: nextRandom())
            pixels[index] = value
            pixels[index + 1] = UInt8(truncatingIfNeeded: value &+ 31)
            pixels[index + 2] = UInt8(truncatingIfNeeded: value &+ 67)
        }
        let pixelData = Data(pixels)
        if let provider = CGDataProvider(data: pixelData as CFData),
           let noise = CGImage(
               width: noiseWidth,
               height: noiseHeight,
               bitsPerComponent: 8,
               bitsPerPixel: 32,
               bytesPerRow: noiseWidth * 4,
               space: CGColorSpaceCreateDeviceRGB(),
               bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
               provider: provider,
               decode: nil,
               shouldInterpolate: false,
               intent: .defaultIntent
           )
        {
            context.draw(noise, in: CGRect(x: 0, y: 0, width: noiseWidth, height: noiseHeight))
        }

        context.setFillColor(CGColor(red: 0.1, green: 0.2, blue: 0.4, alpha: 1))
        for row in 0..<40 {
            context.fill(CGRect(
                x: noiseWidth + 100,
                y: 100 + row * 220,
                width: width - noiseWidth - 200,
                height: 70
            ))
        }
        guard let image = context.makeImage() else {
            return Data()
        }

        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            output,
            UTType.jpeg.identifier as CFString,
            1,
            nil
        ) else {
            return Data()
        }
        CGImageDestinationAddImage(
            destination,
            image,
            [kCGImageDestinationLossyCompressionQuality: 0.58] as CFDictionary
        )
        guard CGImageDestinationFinalize(destination) else {
            return Data()
        }
        return output as Data
    }

    private static func screenshotPNG(seed: Double) -> Data {
        let width = 900
        let height = 1600
        let data = NSMutableData()
        guard
            let context = CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                space: CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue),
            let destination = CGImageDestinationCreateWithData(
                data, UTType.png.identifier as CFString, 1, nil)
        else { return Data() }
        context.setFillColor(CGColor(red: seed, green: 0.28, blue: 0.72, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        context.setFillColor(CGColor(red: 0.96, green: 0.96, blue: 0.98, alpha: 1))
        context.fill(CGRect(x: width / 10, y: height / 3, width: width * 4 / 5, height: height / 2))
        context.setFillColor(CGColor(red: 0.12, green: 0.12 + seed / 4, blue: 0.2, alpha: 1))
        context.fill(CGRect(x: width / 8, y: height / 2, width: width * 3 / 4, height: height / 8))
        guard let image = context.makeImage() else { return Data() }
        CGImageDestinationAddImage(destination, image, nil)
        return CGImageDestinationFinalize(destination) ? data as Data : Data()
    }

    func getWorkItemDocument(workItemID: String) async throws -> String {
        guard workItemID == Self.documentRootID else {
            throw RPCError(
                code: .failedPrecondition,
                message: "`spinyfin/mono` was not found at that path and ref. The file may have moved, "
                    + "or the signed-in account cannot see a private repo by that name.")
        }
        return Self.documentMarkdown
    }

    static func documentPath(for workItemID: String) -> String? {
        switch workItemID {
        case documentRootID: "docs/designs/phone-board-reconnect.md"
        case documentErrorRootID: "docs/investigations/stale-cards.md"
        default: nil
        }
    }

    static func guideAbsenceReason(for workItemID: String) -> String? {
        switch workItemID {
        case documentRootID, documentErrorRootID:
            "No review guide was written because this pull request only changes documents."
        case guideAbsentRootID:
            "The review guide could not be written: the writer stopped before finishing."
        default:
            nil
        }
    }

    static func fixtureCards(productID: String) -> [Boss_Client_V1_NavigatorCard] {
        let now = Date()
        func startedMs(minutesAgo: TimeInterval) -> UInt64 {
            UInt64(max(0, now.addingTimeInterval(-minutesAgo * 60).timeIntervalSince1970 * 1000))
        }
        func makeActivity(
            _ id: String,
            workItemID: String,
            label: String,
            minutesAgo: TimeInterval
        ) -> Boss_Client_V1_NavigatorActivity {
            var activity = Boss_Client_V1_NavigatorActivity()
            activity.executionID = id
            activity.workItemID = workItemID
            activity.label = label
            activity.startedAtMs = startedMs(minutesAgo: minutesAgo)
            return activity
        }
        func makeCard(
            id: String,
            shortID: UInt64,
            title: String,
            section: Boss_Client_V1_NavigatorSection,
            sortKey: String,
            reason: String,
            prNumber: Int? = nil,
            ciStatus: String = "",
            mergeReadiness: String = "",
            mergeTone: String = "",
            merge: Boss_Client_V1_WorkItemMerge? = nil,
            activities: [Boss_Client_V1_NavigatorActivity] = []
        ) -> Boss_Client_V1_NavigatorCard {
            var card = Boss_Client_V1_NavigatorCard()
            card.rootID = id
            card.productID = productID
            card.shortID = shortID
            card.title = title
            card.section = section
            card.sortKey = sortKey
            card.reasonLabel = reason
            if let prNumber {
                card.prURL = "https://github.com/spinyfin/mono/pull/\(prNumber)"
            }
            card.ciStatus = ciStatus
            card.mergeReadiness = mergeReadiness
            card.mergeReadinessTone = mergeTone
            if let merge {
                card.merge = merge
            }
            card.activities = activities
            return card
        }
        func makeReadyMerge(
            sha: String = "9f8e7d6c5b4a",
            canMerge: Bool = true,
            state: Boss_Client_V1_MergeState = .none,
            waitingOn: Boss_Client_V1_MergeWaitReason = .unspecified,
            dropReason: Boss_Client_V1_MergeDropReason = .unspecified,
            detail: String = "",
            refusalReason: Boss_Client_V1_MergeRefusalReason = .unspecified,
            refusalDetail: String = ""
        ) -> Boss_Client_V1_WorkItemMerge {
            var merge = Boss_Client_V1_WorkItemMerge()
            merge.state = state
            merge.waitingOn = waitingOn
            merge.dropReason = dropReason
            merge.detail = detail
            merge.canMerge = canMerge
            merge.prHeadSha = sha
            merge.refusalReason = refusalReason
            merge.refusalDetail = refusalDetail
            return merge
        }

        let working: [Boss_Client_V1_NavigatorCard] = [
            makeCard(
                id: "task-ios-board",
                shortID: 1612,
                title: "Tighten iOS work list cards so more items fit on screen",
                section: .working,
                sortKey: "1-0001",
                reason: "Implementing",
                prNumber: 1471,
                ciStatus: "running",
                activities: [
                    makeActivity("exec-fixture-1", workItemID: "task-ios-board", label: "Implementing", minutesAgo: 12)
                ]
            ),
            makeCard(
                id: "task-nav-order",
                shortID: 1609,
                title: "Match Ready to Merge sort order",
                section: .working,
                sortKey: "1-0002",
                reason: "Reviewing",
                prNumber: 1469,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                activities: [
                    makeActivity("exec-fixture-2", workItemID: "task-nav-order", label: "Reviewing", minutesAgo: 4)
                ]
            ),
            makeCard(
                id: "task-ci-flake",
                shortID: 1605,
                title: "Fix snapshot test timeout on CI",
                section: .working,
                sortKey: "1-0003",
                reason: "Fixing CI",
                prNumber: 1464,
                ciStatus: "failing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                activities: [
                    makeActivity("exec-fixture-3", workItemID: "task-ci-flake", label: "Fixing CI", minutesAgo: 27)
                ]
            ),
            makeCard(
                id: "task-rebase-conflicts",
                shortID: 1602,
                title: "Resolve lockfile conflicts after updating gRPC Swift dependencies",
                section: .working,
                sortKey: "1-0000",
                reason: "Rebasing onto the updated base branch after dependency changes",
                prNumber: 1461,
                ciStatus: "passing",
                mergeReadiness: "Merge: automatic repair review needs attention",
                mergeTone: "attention",
                activities: [
                    makeActivity("exec-fixture-4", workItemID: "task-rebase-conflicts", label: "Rebasing onto the updated base branch after dependency changes", minutesAgo: 2)
                ]
            ),
            makeCard(
                id: "task-stream-retry",
                shortID: 1598,
                title: "Add reconnect backoff to board stream",
                section: .working,
                sortKey: "1-0005",
                reason: "Testing",
                prNumber: 1458,
                ciStatus: "running",
                activities: [
                    makeActivity("exec-fixture-5", workItemID: "task-stream-retry", label: "Testing", minutesAgo: 8),
                    makeActivity("exec-fixture-6", workItemID: "task-stream-retry", label: "Building", minutesAgo: 3),
                ]
            ),
            makeCard(
                id: "task-waiting-prereq",
                shortID: 1594,
                title: "Wire pairing sheet status banner",
                section: .working,
                sortKey: "1-0006",
                reason: "Waiting on prerequisite"
            ),
            makeCard(
                id: "task-markdown-table",
                shortID: 1590,
                title: "Preserve wide table scrolling inside the detail sheet brief",
                section: .working,
                sortKey: "1-0007",
                reason: "Drafting PR",
                prNumber: 1452,
                ciStatus: "passing",
                activities: [
                    makeActivity("exec-fixture-7", workItemID: "task-markdown-table", label: "Drafting PR", minutesAgo: 19)
                ]
            ),
            makeCard(
                id: "task-voiceover-labels",
                shortID: 1586,
                title: "Audit VoiceOver labels for icons",
                section: .working,
                sortKey: "1-0008",
                reason: "Verifying",
                prNumber: 1448,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                activities: [
                    makeActivity("exec-fixture-8", workItemID: "task-voiceover-labels", label: "Verifying", minutesAgo: 5)
                ]
            ),
        ]

        let ready: [Boss_Client_V1_NavigatorCard] = [
            makeCard(
                id: "task-nav-stream",
                shortID: 1610,
                title: "Design checkleft end-to-end GHA test framework",
                section: .ready,
                sortKey: "0-0001",
                reason: "Review",
                prNumber: 1470,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "a1b2c3d4e5f6")
            ),
            makeCard(
                id: "task-long-title",
                shortID: 1608,
                title: "Trim redundant scroll modifiers and guard coordinator reply delivery",
                section: .ready,
                sortKey: "0-0002",
                reason: "Review",
                prNumber: 1468,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "b2c3d4e5f6a1")
            ),
            makeCard(
                id: Self.mergeBlockedRootID,
                shortID: 1604,
                title: "Update client protocol version banner",
                section: .ready,
                sortKey: "0-0003",
                reason: "Changes requested",
                prNumber: 1465,
                ciStatus: "failing",
                mergeReadiness: "Merge: changes requested",
                mergeTone: "attention",
                merge: makeReadyMerge(
                    sha: "c3d4e5f6a1b2",
                    canMerge: false,
                    refusalReason: .changesRequested,
                    refusalDetail: "Address the requested review changes before merging."
                )
            ),
            makeCard(
                id: Self.mergeDroppedOutRootID,
                shortID: 1601,
                title: "Compact device session sheet layout",
                section: .ready,
                sortKey: "0-0004",
                reason: "Queue check failed",
                prNumber: 1462,
                ciStatus: "passing",
                mergeReadiness: "Merge: left queue",
                mergeTone: "attention",
                merge: makeReadyMerge(
                    sha: "d4e5f6a1b2c3",
                    canMerge: true,
                    state: .droppedOut,
                    dropReason: .checksFailed,
                    detail: "Removed from the merge queue after Buildkite check bazel-build-test failed; rebased and ready to retry."
                )
            ),
            makeCard(
                id: Self.questionDismissedRootID, shortID: 1600,
                title: "Reconcile conflicted pull requests after queue eviction",
                section: .ready, sortKey: "0-0004a", reason: "Blocked", prNumber: 3717,
                ciStatus: "fail", mergeReadiness: "Merge: waiting to resolve conflicts", mergeTone: "neutral",
                merge: makeReadyMerge(
                    sha: "1dbb486ba5b9", canMerge: false, state: .droppedOut, dropReason: .checksFailed,
                    refusalReason: .notInReview,
                    refusalDetail: "This item’s question was dismissed; start it again or move it back to Review before merging.")),
            makeCard(
                id: Self.mergeInProgressRootID,
                shortID: 1597,
                title: "Show elapsed timer on active cards",
                section: .ready,
                sortKey: "0-0005",
                reason: "Merging",
                prNumber: 1459,
                ciStatus: "running",
                mergeReadiness: "Merge: in queue",
                mergeTone: "progress",
                merge: makeReadyMerge(
                    sha: "e5f6a1b2c3d4",
                    canMerge: false,
                    state: .inQueue,
                    detail: "Queued at position 2 on main; waiting for merge queue checks to pass."
                )
            ),
            makeCard(
                id: "task-ready-unknown",
                shortID: 1593,
                title: "Handle unknown status values cleanly",
                section: .ready,
                sortKey: "0-0006",
                reason: "Review",
                prNumber: 1455,
                ciStatus: "mystery",
                mergeReadiness: "Merge: unknown",
                mergeTone: "",
                merge: makeReadyMerge(sha: "f6a1b2c3d4e5")
            ),
            makeCard(
                id: "task-ready-clean-1",
                shortID: 1589,
                title: "Remove unused capture fixture helper",
                section: .ready,
                sortKey: "0-0007",
                reason: "Ready to merge",
                prNumber: 1451,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "112233445566")
            ),
            makeCard(
                id: "task-ready-clean-2",
                shortID: 1585,
                title: "Keep Safari PR links opening in the system browser without in-app prompts",
                section: .ready,
                sortKey: "0-0008",
                reason: "Review",
                prNumber: 1449,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "223344556677")
            ),
            makeCard(
                id: Self.outdatedRootID,
                shortID: 1614,
                title: "Refresh review guide after the latest push",
                section: .ready,
                sortKey: "0-0009",
                reason: "Ready to merge",
                prNumber: 5556,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "334455667788")
            ),
            makeCard(
                id: Self.noGuideRootID,
                shortID: 1615,
                title: "Document the pairing handshake",
                section: .ready,
                sortKey: "0-0010",
                reason: "Ready to merge",
                prNumber: 5557,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "445566778899")
            ),
            makeCard(
                id: Self.documentRootID,
                shortID: 1616,
                title: "Design: reconnect handling for the phone board",
                section: .ready,
                sortKey: "0-0011",
                reason: "Review",
                prNumber: 5558,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "556677889900")
            ),
            makeCard(
                id: Self.documentErrorRootID,
                shortID: 1617,
                title: "Investigate stale cards after the phone wakes",
                section: .ready,
                sortKey: "0-0012",
                reason: "Review",
                prNumber: 5559,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "667788990011")
            ),
            makeCard(
                id: Self.guideAbsentRootID,
                shortID: 1618,
                title: "Record the board epoch in the reconnect log",
                section: .ready,
                sortKey: "0-0013",
                reason: "Review",
                prNumber: 5560,
                ciStatus: "passing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good",
                merge: makeReadyMerge(sha: "778899001122")
            ),
        ]

        var detailsGuide = ready.first { $0.rootID == Self.readyGuideRootID }!
        detailsGuide.rootID = Self.detailsGuideRootID
        detailsGuide.section = .working
        detailsGuide.merge.state = .droppedOut
        detailsGuide.merge.detail = "The previous merge request ended; ready to retry."
        return working + ready + [detailsGuide]
    }

    static let detailsGuideRootID = "task-details-guide"
    static let readyGuideRootID = "task-nav-stream"
    static let outdatedRootID = "task-outdated-guide"
    static let noGuideRootID = "task-no-guide"
    static let mergeInProgressRootID = "task-ready-running"
    static let mergeBlockedRootID = "task-ready-failing-ci"
    static let mergeDroppedOutRootID = "task-ready-conflict"
    static let questionDismissedRootID = "task-question-dismissed"
    static let questionOpenMergeRootID = "task-q-open-merge"
    static let questionYesNoRootID = "task-q-yes-no"
    static let questionYesNoWaitRootID = "task-q-yes-no-wait"
    static let questionMultipleChoiceRootID = "task-q-multiple-choice"
    static let questionPerItemChoiceRootID = "task-q-per-item"
    static let questionCreatePrereqRootID = "task-q-create-prereq"
    static let questionLinkPrereqRootID = "task-q-link-prereq"
    static let questionPreparingRootID = "task-q-preparing"
    static let questionResolvedRootID = "task-q-resolved"
    static let questionStuckPlanRootID = "task-q-stuck-plan"

    static func summaryFromQuestion(_ question: Boss_Client_V1_OwnerQuestion) -> Boss_Client_V1_OwnerQuestionSummary {
        var summary = Boss_Client_V1_OwnerQuestionSummary()
        summary.questionID = question.questionID
        summary.workItemID = question.workItemID
        summary.text = question.text
        summary.kind = question.kind
        summary.askedAt = question.askedAt
        summary.preparing = question.preparing
        summary.contentVersion = question.contentVersion
        return summary
    }

    static func stuckPlanCard(productID: String) -> Boss_Client_V1_NavigatorCard {
        var card = Boss_Client_V1_NavigatorCard()
        card.rootID = questionStuckPlanRootID
        card.productID = productID
        card.shortID = 1634
        card.title = "Design the feature switch cleanup workflow"
        card.section = .needsAttention
        card.sortKey = "0|0000|z"
        card.reasonLabel = "Question"
        card.ownerQuestions = fullQuestions(for: questionStuckPlanRootID).map(summaryFromQuestion)
        return card
    }

    static func questionCards(productID: String) -> [Boss_Client_V1_NavigatorCard] {
        let specs: [(rootID: String, shortID: UInt64, title: String, pr: Int, sortKey: String, merging: Bool)] = [
            (questionCreatePrereqRootID, 1621, "Split client protocol update into smaller PRs", 1482, "0|0001|a", false),
            (questionPerItemChoiceRootID, 1624, "Address review findings on cache invalidation", 1485, "0|0002|b", true),
            (questionPreparingRootID, 1627, "Decide fallback for empty review guides", 1488, "0|0003|c", false),
            (questionYesNoRootID, 1629, "Keep existing pairing link expiry window", 1490, "0|0004|d", false),
            (questionYesNoWaitRootID, 1630, "Ship push notification entitlement update", 1491, "0|0005|e", false),
            (questionMultipleChoiceRootID, 1631, "Choose retry policy for board stream reconnects", 1492, "0|0006|f", false),
            (questionLinkPrereqRootID, 1632, "Wait for shared table layout helper", 1493, "0|0007|g", false),
            (questionResolvedRootID, 1633, "Confirm banner wording for unpaired devices", 1494, "0|0008|h", false),
            (questionOpenMergeRootID, 1635, "Keep existing pairing link expiry window", 1495, "0|0009|i", false),
        ]
        return specs.map { spec in
            var card = Boss_Client_V1_NavigatorCard()
            card.rootID = spec.rootID
            card.productID = productID
            card.shortID = spec.shortID
            card.title = spec.title
            card.section = .needsAttention
            card.sortKey = spec.sortKey
            card.reasonLabel = "Question"
            card.prURL = "https://github.com/spinyfin/mono/pull/\(spec.pr)"
            card.ciStatus = "passing"
            if spec.merging {
                card.mergeReadiness = "Merge: in queue"
                card.mergeReadinessTone = "progress"
                card.merge.state = .inQueue
                card.merge.detail = "Queued behind PR #1480; paused on open question."
            } else if spec.rootID == questionOpenMergeRootID {
                (card.mergeReadiness, card.mergeReadinessTone) = ("Merge: paused", "attention")
                (card.merge.state, card.merge.dropReason, card.merge.prHeadSha) = (.droppedOut, .blocked, "9f8e7d6c5b4a")
                (card.merge.refusalReason, card.merge.refusalDetail) = (.openQuestion, "Answer the open question on this item before merging.")
            }
            card.ownerQuestions = fullQuestions(for: spec.rootID).map(summaryFromQuestion)
            return card
        }
    }

    static func fullQuestions(for rootID: String) -> [Boss_Client_V1_OwnerQuestion] {
        let now = Date()
        func iso(minutesAgo: TimeInterval) -> String {
            ISO8601DateFormatter().string(from: now.addingTimeInterval(-minutesAgo * 60))
        }
        func answerChoice(_ label: String, confirm: String? = nil) -> Boss_Client_V1_OwnerQuestionAnswerChoice {
            var choice = Boss_Client_V1_OwnerQuestionAnswerChoice()
            choice.label = label
            if let confirm {
                choice.needsConfirmation = true
                choice.confirmationEffect = confirm
            }
            return choice
        }
        switch rootID {
        case questionYesNoRootID, questionOpenMergeRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-yes-no"
            q.workItemID = rootID
            q.text = "Keep the 15-minute expiry window for pairing links?"
            q.kind = .yesNo
            q.askedAt = iso(minutesAgo: 42)
            q.contentVersion = "v1-yn"
            q.explanation = """
                Context:
                Pairing links currently expire after 15 minutes. Shortening the window to 5 minutes adds a failure case when someone copies a link from Mac to iPhone.
                Yes:
                Keep the 15-minute expiry window and finish the pull request as written.
                No:
                Shorten the expiry window to 5 minutes and add a countdown label in the pairing sheet.
                Recommendation:
                Yes, keeping 15 minutes matches the existing Mac pairing flow and avoids unnecessary churn.
                Details:
                Checked `pairing_invite.rs`: `INVITE_TTL_SECS = 900`. All existing unit tests expect 900s.
                """
            if rootID == questionOpenMergeRootID {
                q.explanation = "Context:\nShortening the window to 5 minutes adds a copy-link timeout.\nRecommendation:\nKeep 15 minutes."
            }
            q.answerChoices = [answerChoice("Yes"), answerChoice("No")]
            return [q]
        case questionYesNoWaitRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-yes-no-wait"
            q.workItemID = rootID
            q.text = "Merge the entitlement change before provisioning is updated?"
            q.kind = .yesNoWait
            q.askedAt = iso(minutesAgo: 28)
            q.contentVersion = "v1-ynw"
            var task = Boss_Client_V1_OwnerQuestionPrerequisiteTask()
            task.name = "Enable Push Notifications in Apple Developer portal"
            task.brief = "Turn on the capability for `dev.spinyfin.bossios` and download the updated provisioning profile."
            task.confirmedByPerson = true
            q.prerequisiteTask = task
            q.explanation = """
                Context:
                The simulator build passes with the new entitlement, but physical-device signing requires the matching capability on the provisioning profile.
                Yes:
                Merge now and update the provisioning profile before the next device build.
                No:
                Create a reminder task for you to update the profile and hold this PR until it is done.
                Recommendation:
                I recommend No, wait so physical-device installs do not break on main.
                """
            q.answerChoices = [
                answerChoice("Yes"),
                answerChoice("No, wait", confirm: "This parks this work until the other task is done."),
            ]
            return [q]
        case questionMultipleChoiceRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-multiple-choice"
            q.workItemID = rootID
            q.text = "Which backoff policy should the board stream use after a disconnect?"
            q.kind = .multipleChoice
            q.askedAt = iso(minutesAgo: 19)
            q.contentVersion = "v1-mc"
            q.choices = [
                "Exponential with jitter (1s to 30s)",
                "Fixed 5-second retry",
                "Wait for foreground or manual Retry",
            ]
            var deferral = Boss_Client_V1_OwnerQuestionScopeDeferral()
            deferral.givesUp = "Manual-only retry leaves the board stale during brief Wi-Fi drops."
            deferral.confirmEffect = "Applies the chosen retry policy on the phone stream."
            var record = Boss_Client_V1_OwnerQuestionScopeDeferralRecord()
            record.id = "rec-1"
            record.workItemID = "task-backoff-metrics"
            record.summary = "Add reconnect telemetry counters"
            record.prURL = "https://github.com/spinyfin/mono/pull/1499"
            record.reason = "Kept out of this behavior PR."
            deferral.records = [record]
            q.scopeDeferral = deferral
            q.explanation = """
                Context:
                Brief tailnet transitions drop the HTTP/2 stream for a few seconds.
                Exponential with jitter (1s to 30s):
                Reconnects quickly after short drops while avoiding synchronized retries across devices.
                Fixed 5-second retry:
                Predictable recovery, slightly higher idle traffic during outages.
                Wait for foreground or manual Retry:
                Zero background retries, but stale rows stay on screen until tapped.
                Recommendation:
                I recommend Exponential with jitter (1s to 30s) because it matches the existing chat stream.
                """
            q.answerChoices = q.choices.map { answerChoice($0) }
            return [q]
        case questionPerItemChoiceRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-per-item"
            q.workItemID = rootID
            q.text = "Decide how to handle the two review findings on cache invalidation."
            q.kind = .perItemChoice
            q.askedAt = iso(minutesAgo: 55)
            q.contentVersion = "v1-pic"
            q.choices = ["Fix in this PR", "Accept: leave out of this PR"]
            q.bulkLabels = ["Fix all", "Accept all"]
            var subject = Boss_Client_V1_OwnerQuestionSubject()
            subject.prNumber = 1485
            subject.prURL = "https://github.com/spinyfin/mono/pull/1485"
            subject.workItemID = rootID
            subject.workItemName = "Address review findings on cache invalidation"
            q.subject = subject
            var f1 = Boss_Client_V1_OwnerQuestionChoiceItem()
            f1.id = "F1"
            f1.severity = "high"
            f1.label = "Drop stale cached cards immediately when capability turns off"
            f1.summary = "Cached question summaries stay visible until the next snapshot arrives."
            f1.file = "tools/boss/app-ios/Sources/Work/WorkBoardViewModel.swift"
            f1.sourceURL = "https://github.com/spinyfin/mono/pull/1485#discussion_r1"
            f1.sourceLabel = "Review comment"
            f1.recommendation = "Fix in this PR because the switch must clear cached question data on every frame."
            f1.recommendedChoice = "Fix in this PR"
            f1.evidence = "Reproduced by toggling owner-questions/1 off while the list remained open."
            f1.detail = """
                What this question is asking:
                Whether to filter cached question cards on read when the capability flips off.
                What the finding wants:
                Check the capability flag when reading cards rather than waiting for the resubscribed snapshot.
                What the scope increase would be:
                About 6 lines in `WorkBoardViewModel.swift` plus one unit test.
                What happens if you drop it:
                Stale question rows briefly remain visible until the new snapshot replaces them.
                Recommendation:
                Fix in this PR
                The fix is tiny and closes a real race with the off switch.
                Details:
                Observed on simulator disconnect/reconnect replay.
                """
            var f2 = Boss_Client_V1_OwnerQuestionChoiceItem()
            f2.id = "F2"
            f2.severity = "medium"
            f2.label = "Extract shared relative-time formatter"
            f2.summary = "Timestamp formatting mirrors the Mac helper in a second call site."
            f2.file = "tools/boss/app-ios/Sources/Work/OwnerQuestionView.swift"
            f2.sourceURL = "https://github.com/spinyfin/mono/pull/1485#discussion_r2"
            f2.sourceLabel = "Review report"
            f2.recommendation = "Accept: leave out of this PR to keep the diff focused."
            f2.recommendedChoice = "Accept: leave out of this PR"
            var sd = Boss_Client_V1_OwnerQuestionScopeDeferral()
            sd.requiredByOriginalBrief = false
            sd.givesUp = "Leaves a 3-line wrapper in OwnerQuestionView.swift."
            sd.confirmEffect = "Accepts the finding without adding a cross-app edit."
            sd.rejectEffect = "Moves the helper into FriendlyDate in this PR."
            f2.scopeDeferral = sd
            q.choiceItems = [f1, f2]
            q.answerChoices = q.choices.map { answerChoice($0) }
            return [q]
        case questionCreatePrereqRootID:
            var q1 = Boss_Client_V1_OwnerQuestion()
            q1.questionID = "oq-create-prereq"
            q1.workItemID = "rev-1621-1"
            q1.text = "Split the schema update into a separate prerequisite pull request?"
            q1.kind = .createPrerequisiteTask
            q1.askedAt = iso(minutesAgo: 95)
            q1.contentVersion = "v1-cp"
            var labels = Boss_Client_V1_OwnerQuestionOptionLabels()
            labels.yes = "Split"
            labels.no = "Bypass limit"
            q1.optionLabels = labels
            var task = Boss_Client_V1_OwnerQuestionPrerequisiteTask()
            task.name = "Add board proto fields and capability flag"
            task.brief = "Land the additive proto schema and default-on feature flag ahead of the iOS UI change."
            q1.prerequisiteTask = task
            var prov = Boss_Client_V1_OwnerQuestionProvenance()
            prov.gatekeeperEventID = "evt-1621"
            prov.origin = .rewritten
            prov.forwardedRewrite = true
            prov.decisionSummary = "Forwarded because the split touches 48 files against a 45-file cap."
            var orig = Boss_Client_V1_OwnerQuestionOriginalSnapshot()
            orig.text = "Raw worker prompt: schema + engine + iOS together hits 48 files."
            orig.explanation = "Should I split the proto update first or proceed as one PR?"
            prov.originalQuestion = orig
            q1.provenance = prov
            q1.explanation = """
                Context:
                Including both the protocol changes and the iPhone UI reaches 48 files, slightly above the 45-file guideline.
                Split:
                Land the protocol and engine changes first, then rebase the iPhone UI onto main.
                Bypass limit:
                Keep the end-to-end change in one pull request so reviewers see both sides together.
                Recommendation:
                I recommend Split so each pull request stays smaller and easier to verify.
                Details:
                48 non-deleted files changed across 3 packages.
                """
            q1.answerChoices = [
                answerChoice("Split", confirm: "This parks this work until the other task is done."),
                answerChoice("Bypass limit", confirm: "This grants an exception to the file-count limit."),
            ]
            var q2 = Boss_Client_V1_OwnerQuestion()
            q2.questionID = "oq-create-prereq-2"
            q2.workItemID = "rev-1621-2"
            q2.text = "Also include the updated capture fixtures in the follow-up PR?"
            q2.kind = .yesNo
            q2.askedAt = iso(minutesAgo: 62)
            q2.contentVersion = "v1-cp-2"
            q2.explanation = "The second revision asked whether to keep capture fixtures alongside the UI changes."
            q2.answerChoices = [answerChoice("Yes"), answerChoice("No")]
            return [q1, q2]
        case questionLinkPrereqRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-link-prereq"
            q.workItemID = rootID
            q.text = "Wait for the existing shared table layout PR before continuing?"
            q.kind = .linkPrerequisiteTask
            q.askedAt = iso(minutesAgo: 15)
            q.contentVersion = "v1-lp"
            var existing = Boss_Client_V1_OwnerQuestionPrerequisiteTask()
            existing.name = "Refactor shared horizontal table scrolling"
            existing.prURL = "https://github.com/spinyfin/mono/pull/1478"
            existing.existing = true
            q.prerequisiteTask = existing
            q.explanation = """
                Context:
                PR #1478 is already updating the shared table layout used inside the question detail view.
                Yes:
                Link this task behind PR #1478 and resume automatically after it merges.
                No:
                Continue now with the current table helper and rebase later if needed.
                Recommendation:
                I recommend Yes to avoid resolving layout conflicts twice.
                """
            q.answerChoices = [
                answerChoice("Yes", confirm: "This parks this work until the other task is done."),
                answerChoice("No"),
            ]
            return [q]
        case questionPreparingRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-preparing"
            q.workItemID = rootID
            q.text = "Should tasks with an unavailable review guide still lead with the brief?"
            q.kind = .yesNo
            q.askedAt = iso(minutesAgo: 6)
            q.preparing = true
            q.contentVersion = "v1-prep"
            q.explanation = "When a guide cannot be generated, the detail sheet falls back to the brief and shows a notice."
            q.answerChoices = [answerChoice("Yes"), answerChoice("No")]
            return [q]
        case questionStuckPlanRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-stuck-plan"
            q.workItemID = rootID
            q.text = StuckPlanCaptureFixture.text
            q.kind = .multipleChoice
            q.askedAt = iso(minutesAgo: 12)
            q.contentVersion = "v1-stuck"
            q.choices = ["Use simpler approach", "Approve as-is", "Send back"]
            q.explanation = StuckPlanCaptureFixture.explanation
            q.answerChoices = q.choices.map { answerChoice($0) }
            return [q]
        case questionResolvedRootID:
            var q = Boss_Client_V1_OwnerQuestion()
            q.questionID = "oq-resolved"
            q.workItemID = rootID
            q.text = "Use the shorter unpaired-device banner copy on iPhone?"
            q.kind = .yesNo
            q.askedAt = iso(minutesAgo: 11)
            q.contentVersion = "v1-res"
            q.explanation = "Proposed shorter copy: 'Pair this iPhone again to view work items.'"
            q.answerChoices = [answerChoice("Yes"), answerChoice("No")]
            return [q]
        default:
            return []
        }
    }
    static let documentRootID = "task-design-document"
    static let documentErrorRootID = "task-document-error"
    static let guideAbsentRootID = "task-guide-absent"

    static func summary(for workItemID: String) -> Boss_Client_V1_ReviewGuideSummary? {
        switch workItemID {
        case detailsGuideRootID, readyGuideRootID, mergeInProgressRootID, mergeBlockedRootID,
            mergeDroppedOutRootID, questionDismissedRootID:
            var summary = Boss_Client_V1_ReviewGuideSummary()
            summary.state = .ready
            summary.readableVersionID = "ver-ready"
            summary.current = true
            return summary
        case outdatedRootID:
            var summary = Boss_Client_V1_ReviewGuideSummary()
            summary.state = .ready
            summary.readableVersionID = "ver-outdated"
            summary.current = false
            return summary
        default:
            return nil
        }
    }

    static func guide(for workItemID: String) -> Boss_Client_V1_ReviewGuide? {
        switch workItemID {
        case detailsGuideRootID, readyGuideRootID, mergeInProgressRootID, mergeBlockedRootID,
            mergeDroppedOutRootID, questionDismissedRootID:
            var guide = Boss_Client_V1_ReviewGuide()
            guide.versionID = "ver-ready"
            guide.markdown = longGuideMarkdown
            guide.generatedAt = "2026-12-26T12:00:00Z"
            guide.current = true
            return guide
        case outdatedRootID:
            var guide = Boss_Client_V1_ReviewGuide()
            guide.versionID = "ver-outdated"
            guide.markdown = """
                # Review guide

                This explanation was generated against an earlier head of the pull request.

                ## What changed

                The handshake now advertises optional capabilities. An older engine omits them.

                ```swift
                let capabilities = advertisedServerCapabilities(flags)
                ```
                """
            guide.generatedAt = "2026-12-24T09:00:00Z"
            guide.current = false
            return guide
        default:
            return nil
        }
    }

    static let documentMarkdown: String = {
        let opening = """
            # Reconnect handling

            The phone drops its stream when it sleeps. This design says what the board shows while it comes back.

            | State | What the board shows | What it does next |
            | --- | --- | --- |
            | Connecting | The last snapshot, dimmed, with a banner naming the engine it is trying to reach. | Retries with backoff until the stream answers. |
            | Caught up | Live cards. | Applies deltas as they arrive. |
            | Unauthorized | The pairing screen. | Stops retrying until the phone is paired again. |

            See the [client protocol](../../protocol-client/README.md) and the [gRPC guide](https://grpc.io/docs/).

            ![State diagram](diagrams/reconnect.png)

            ```swift
            func backoff(attempt: Int) -> Duration { .seconds(min(30, 1 << attempt)) }
            ```
            """
        let sections = (1...12).map { number in
            """
            ## Case \(number)

            A phone that wakes after a long sleep asks for a fresh snapshot rather than replaying every delta it missed, so the board is correct after one round trip.
            """
        }
        return ([opening] + sections).joined(separator: "\n\n")
    }()

    static let longGuideMarkdown = """
        # Review guide

        This pull request adds a read-only Navigator stream for the phone board.

        ## Handshake

        | Check | What to look for |
        | --- | --- |
        | Guide-first layout | Ready items with a readable guide open on that guide, including while a newer version is being written, with the brief collapsed underneath so the explanation is the first thing a person reads. |
        | In-progress items | In-progress items still lead with the brief. The review guide sits in a disclosure the person expands, and opening the sheet does not count as reading the guide. |
        | Missing capability | A missing capability keeps the brief as the lead even when a series exists, so an older engine never strands someone on an empty guide pane. |
        | `review-guide/1` | Advertised when the flag is on; omitted on an older engine, which then returns `UNIMPLEMENTED` for GetReviewGuide. |

        Wide tables wrap long prose to the phone width. Tables that cannot compress still scroll sideways.

        ## Why this is ready

        The engine already has the Mac review-guide handlers. The phone now reads the same rows without starting generation.

        ## What to check

        1. Ready items with a readable guide open on that guide, including while a newer version is being written.
        2. In-progress items still lead with the brief. The review guide sits in a disclosure the person expands.
        3. A missing capability keeps the brief as the lead even when a series exists.

        ## Code

        ```swift
        func loadReviewGuide(workItemID: String, onOpen: Bool) async throws -> Boss_Client_V1_GetReviewGuideResponse {
            try await transport.getReviewGuide(workItemID: workItemID, onOpen: onOpen)
        }
        ```

        Opening a leading guide sends `on_open=true` once. Expanding a secondary guide sends it on first expand. Retry after a failed load still counts as that opening.

        ## Attachments

        The phone API does not serve guide images. Caption fallback: ![Architecture diagram](https://example.invalid/guide.png "BoardService review-guide fetch").

        See the [client protocol README](https://github.com/spinyfin/mono) for handshake skew.
        """
}
#endif
