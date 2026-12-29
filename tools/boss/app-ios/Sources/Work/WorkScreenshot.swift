import BossClientProtocol
import Foundation

/// One screenshot row from `BoardService.ListWorkItemScreenshots`.
struct WorkScreenshot: Identifiable, Hashable, Sendable {
    let id: String
    let executionID: String
    let workItemID: String
    let caption: String
    let mediaType: String
    let pixelWidth: Int
    let pixelHeight: Int
    let byteLen: UInt64
    let sourceName: String
    let createdAt: String
    let reclaimedAt: String?
    let revisionSeq: Int?

    init(_ screenshot: Boss_Client_V1_WorkItemScreenshot) {
        id = screenshot.screenshotID
        executionID = screenshot.executionID
        workItemID = screenshot.workItemID
        caption = screenshot.caption
        mediaType = screenshot.mediaType
        pixelWidth = Int(screenshot.pixelWidth)
        pixelHeight = Int(screenshot.pixelHeight)
        byteLen = screenshot.byteLen
        sourceName = screenshot.sourceName
        createdAt = screenshot.createdAt
        reclaimedAt = screenshot.hasReclaimedAt ? screenshot.reclaimedAt : nil
        revisionSeq = screenshot.hasRevisionSeq ? Int(screenshot.revisionSeq) : nil
    }

    var isRemoved: Bool { reclaimedAt != nil }

    var displayTitle: String {
        let trimmed = caption.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? sourceName : trimmed
    }

    var accessibilityLabel: String { displayTitle }

    var cacheKey: String { "\(workItemID)/\(id)" }

    func isFromEarlierRevision(than rootID: String) -> Bool {
        !rootID.isEmpty && workItemID != rootID
    }

    func revisionLabel(rootID: String) -> String? {
        guard isFromEarlierRevision(than: rootID) else { return nil }
        if let revisionSeq {
            return "Earlier revision R\(revisionSeq)"
        }
        return "Earlier revision"
    }
}