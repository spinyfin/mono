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
        var working = Boss_Client_V1_NavigatorCard()
        working.rootID = "task-ios-board"
        working.productID = productID
        working.shortID = 412
        working.title = "Add read-only In Progress and Ready tabs"
        working.section = .working
        working.sortKey = "1-0001"
        working.reasonLabel = "Implementing"
        working.ciStatus = "running"
        var activity = Boss_Client_V1_NavigatorActivity()
        activity.executionID = "exec-fixture-1"
        activity.workItemID = working.rootID
        activity.label = "Implementing"
        activity.startedAtMs = UInt64(max(0, Date().addingTimeInterval(-720).timeIntervalSince1970 * 1000))
        working.activities = [activity]

        var ready = Boss_Client_V1_NavigatorCard()
        ready.rootID = "task-nav-stream"
        ready.productID = productID
        ready.shortID = 408
        ready.title = "Implement BoardService Navigator delta ring"
        ready.section = .ready
        ready.sortKey = "0-0001"
        ready.reasonLabel = "Ready to merge"
        ready.prURL = "https://github.com/spinyfin/mono/pull/5555"
        ready.ciStatus = "passing"
        ready.mergeReadiness = "Merge: no conflicts"

        return [working, ready]
    }
}
#endif
