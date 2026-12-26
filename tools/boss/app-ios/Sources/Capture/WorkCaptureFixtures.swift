// Fixtures never ship to a physical device. macOS is included for unit tests.
#if targetEnvironment(simulator) || os(macOS)
import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore

/// Canned read-only board data for Simulator screenshots: no network calls.
struct FixtureBoardTransport: BoardTransport {
    static var fixtureProducts: [Boss_Client_V1_ProductSummary] {
        var mono = Boss_Client_V1_ProductSummary()
        mono.productID = "prod-mono"
        mono.name = "mono"
        return [mono]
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
            snapshot.cards = Self.fixtureCards(productID: productID)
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
            try await Task.sleep(for: .seconds(3600))
        }
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        guard let card = Self.fixtureCards(productID: "prod-mono").first(where: { $0.rootID == workItemID }) else {
            throw RPCError(code: .notFound, message: "Work item not found.")
        }
        var item = Boss_Client_V1_WorkItem()
        item.workItemID = card.rootID
        item.rootID = card.rootID
        item.productID = card.productID
        item.title = card.title
        item.shortID = card.shortID
        item.status = card.section == .ready ? "in_review" : "active"
        item.card = card
        item.descriptionMarkdown = """
            ## Summary

            Read-only fixture brief for **\(card.title)**.

            - Streams live card updates from `BoardService.WatchNavigator`.
            - Opens the pull request in Safari when available.
            """
        return item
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
            card.activities = activities
            return card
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
                mergeTone: "good"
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
                mergeTone: "good"
            ),
            makeCard(
                id: "task-ready-failing-ci",
                shortID: 1604,
                title: "Update client protocol version banner",
                section: .ready,
                sortKey: "0-0003",
                reason: "Needs CI fix",
                prNumber: 1465,
                ciStatus: "failing",
                mergeReadiness: "Merge: no conflicts",
                mergeTone: "good"
            ),
            makeCard(
                id: "task-ready-conflict",
                shortID: 1601,
                title: "Compact device session sheet layout",
                section: .ready,
                sortKey: "0-0004",
                reason: "Needs rebase",
                prNumber: 1462,
                ciStatus: "passing",
                mergeReadiness: "Merge: automatic repair review needs attention",
                mergeTone: "attention"
            ),
            makeCard(
                id: "task-ready-running",
                shortID: 1597,
                title: "Show elapsed timer on active cards",
                section: .ready,
                sortKey: "0-0005",
                reason: "Review",
                prNumber: 1459,
                ciStatus: "running",
                mergeReadiness: "Merge: waiting",
                mergeTone: "pending"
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
                mergeTone: ""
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
                mergeTone: "good"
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
                mergeTone: "good"
            ),
        ]

        return working + ready
    }
}
#endif
