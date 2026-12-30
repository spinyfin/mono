import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Synchronization
import XCTest

@testable import BossIOS

/// Serves documents from a script of results, one per request.
private final class DocumentTransport: BoardTransport, Sendable {
    private let results: Mutex<[Result<String, RPCError>]>
    private let requested = Mutex<[String]>([])

    init(_ results: [Result<String, RPCError>]) {
        self.results = Mutex(results)
    }

    var requestedIDs: [String] { requested.withLock { $0 } }

    @MainActor func navigator(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection]
    ) -> NavigatorStreamStore {
        FixtureBoardTransport().navigator(productID: productID, sections: sections)
    }

    func getWorkItem(workItemID: String) async throws -> Boss_Client_V1_WorkItem {
        throw RPCError(code: .notFound, message: "missing \(workItemID)")
    }

    func getWorkItemDocument(workItemID: String) async throws -> String {
        requested.withLock { $0.append(workItemID) }
        return try results.withLock { $0.removeFirst() }.get()
    }
}

private func readableGuide() -> Boss_Client_V1_ReviewGuideSummary {
    var summary = Boss_Client_V1_ReviewGuideSummary()
    summary.state = .ready
    summary.readableVersionID = "ver-1"
    summary.current = true
    return summary
}

private func guideWithoutVersion(_ state: Boss_Client_V1_ReviewGuideState) -> Boss_Client_V1_ReviewGuideSummary {
    var summary = Boss_Client_V1_ReviewGuideSummary()
    summary.state = state
    return summary
}

private func lead(
    _ section: Boss_Client_V1_NavigatorSection,
    summary: Boss_Client_V1_ReviewGuideSummary? = nil,
    guideCapability: Bool = true,
    guideMissing: Bool = false,
    offersDocument: Bool = true
) -> WorkPresentation.DetailLead {
    WorkPresentation.detailLead(
        section: section,
        hasCapability: guideCapability,
        summary: summary,
        guideMissing: guideMissing,
        offersDocument: offersDocument
    )
}

private func chunks(of markdown: String, size: Int) -> [Boss_Client_V1_WorkItemDocumentChunk] {
    let data = Data(markdown.utf8)
    return stride(from: 0, to: data.count, by: size).map { offset in
        var chunk = Boss_Client_V1_WorkItemDocumentChunk()
        chunk.offset = UInt64(offset)
        chunk.markdown = data.subdata(in: offset..<min(offset + size, data.count))
        chunk.markdownByteLen = offset == 0 ? UInt64(data.count) : 0
        chunk.eof = offset + size >= data.count
        return chunk
    }
}

final class WorkItemDocumentLayoutTests: XCTestCase {
    func testReadyItemWithADocumentAndNoGuideLeadsWithTheDocument() {
        XCTAssertEqual(lead(.ready), .document)
        XCTAssertEqual(lead(.ready, summary: guideWithoutVersion(.failed)), .document)
        XCTAssertEqual(lead(.ready, summary: guideWithoutVersion(.generating)), .document)
        XCTAssertEqual(lead(.ready, summary: readableGuide(), guideMissing: true), .document)
        // An engine with no review guides at all can still serve the document.
        XCTAssertEqual(lead(.ready, guideCapability: false), .document)
    }

    func testReadableGuideStaysFirstWhenTheItemAlsoHasADocument() {
        XCTAssertEqual(lead(.ready, summary: readableGuide()), .reviewGuide)
    }

    func testItemsOutsideReadyKeepTheBriefFirst() {
        XCTAssertEqual(lead(.working), .brief)
        XCTAssertEqual(lead(.working, summary: readableGuide()), .brief)
    }

    func testOlderEngineOrItemWithoutADocumentKeepsTheBrief() {
        var item = Boss_Client_V1_WorkItem()
        XCTAssertFalse(WorkPresentation.offersDocument(hasCapability: true, item: item))
        item.document = Boss_Client_V1_WorkItemDocument()
        XCTAssertTrue(WorkPresentation.offersDocument(hasCapability: true, item: item))
        XCTAssertFalse(WorkPresentation.offersDocument(hasCapability: false, item: item))
        XCTAssertFalse(WorkPresentation.offersDocument(hasCapability: true, item: nil))

        XCTAssertEqual(lead(.ready, offersDocument: false), .brief)
    }

    func testAbsenceReasonComesFromTheEngine() {
        var item = Boss_Client_V1_WorkItem()
        XCTAssertNil(WorkPresentation.guideAbsenceReason(from: item))
        item.reviewGuideAbsenceReason = "No review guide was written because this pull request only changes documents."
        XCTAssertEqual(
            WorkPresentation.guideAbsenceReason(from: item),
            "No review guide was written because this pull request only changes documents.")
    }

    func testDescribeDocumentErrors() {
        func describe(_ code: RPCError.Code, _ message: String) -> String {
            WorkPresentation.describeWorkItemDocument(RPCError(code: code, message: message))
        }
        XCTAssertEqual(describe(.failedPrecondition, "The file may have moved."), "The file may have moved.")
        XCTAssertEqual(describe(.failedPrecondition, "`owner/repo` was not found."), "owner/repo was not found.")
        XCTAssertEqual(describe(.notFound, "no document"), "This item no longer has a document.")
        XCTAssertEqual(describe(.unimplemented, "old"), "This engine does not serve documents.")
        XCTAssertEqual(describe(.unavailable, "down"), "Could not reach the engine.")
        XCTAssertEqual(
            describe(.unauthenticated, "revoked"),
            "This iPhone is no longer authorized to view this document.")
        XCTAssertEqual(
            WorkPresentation.describeWorkItemDocument(IncompleteWorkItemDocument()),
            "Could not load the document.")
    }
}

final class WorkItemDocumentAssemblyTests: XCTestCase {
    func testDocumentLargerThanTheUnaryLimitArrivesWhole() throws {
        // Larger than the 4 MiB a unary response can carry.
        let markdown = String(repeating: "| état | ✅ |\n", count: 300_000)
        XCTAssertGreaterThan(markdown.utf8.count, 4 * 1024 * 1024)

        var assembly = WorkItemDocumentAssembly()
        for chunk in chunks(of: markdown, size: 64 * 1024) {
            try assembly.append(chunk)
        }
        XCTAssertEqual(try assembly.markdown(), markdown)
    }

    func testShortOrGappedStreamIsRefused() throws {
        let parts = chunks(of: String(repeating: "a", count: 100), size: 40)

        var short = WorkItemDocumentAssembly()
        try short.append(parts[0])
        XCTAssertThrowsError(try short.markdown())

        var gapped = WorkItemDocumentAssembly()
        try gapped.append(parts[0])
        XCTAssertThrowsError(try gapped.append(parts[2]))
    }
}

@MainActor
final class WorkItemDocumentLoaderTests: XCTestCase {
    func testUnexpandedDocumentLoadsWhenAnOpenItemMovesToReady() async {
        let transport = DocumentTransport([.success("# Design")])
        let loader = WorkItemDocumentLoader(board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport), workItemID: "item-1")

        // The sheet opens in Working without expanding its document.
        await loader.loadIfLeading(lead(.working))
        XCTAssertTrue(transport.requestedIDs.isEmpty)
        XCTAssertNil(loader.markdown)

        // The live card changes section while the same sheet and loader stay open.
        await loader.loadIfLeading(lead(.ready))
        XCTAssertEqual(transport.requestedIDs, ["item-1"])
        XCTAssertEqual(loader.markdown, "# Design")
        XCTAssertNil(loader.errorMessage)
        XCTAssertFalse(loader.isLoading)

        await loader.loadIfLeading(lead(.working))
        await loader.loadIfLeading(lead(.ready))
        XCTAssertEqual(transport.requestedIDs, ["item-1"])
    }

    func testDeletedDocumentShowsWhyAndRetryLoadsIt() async {
        let transport = DocumentTransport([
            .failure(RPCError(code: .failedPrecondition, message: "The file may have moved.")),
            .success("# Design"),
        ])
        let loader = WorkItemDocumentLoader(board: WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport), workItemID: "item-1")

        await loader.load()
        XCTAssertNil(loader.markdown)
        XCTAssertEqual(loader.errorMessage, "The file may have moved.")
        XCTAssertFalse(loader.isLoading)

        await loader.load()
        XCTAssertEqual(loader.markdown, "# Design")
        XCTAssertNil(loader.errorMessage)
        // The phone names the work item and nothing else.
        XCTAssertEqual(transport.requestedIDs, ["item-1", "item-1"])
    }
}

@MainActor
final class WorkItemDocumentMarkdownTests: XCTestCase {
    private let source = """
        [relative](../README.md) [anchor](#why) [reference][ref] [web](https://example.com/a) \
        ![diagram](diagram.png) ![by reference][ref]

        [ref]: docs/other.md
        """

    func testOnlyOpenableLinksStayAndNoImageIsFetched() throws {
        let parsed = try PhoneMarkdownParser(plainTextUnopenableLinks: true).attributedString(for: source)

        XCTAssertEqual(parsed.runs.compactMap { $0.link?.absoluteString }, ["https://example.com/a"])
        XCTAssertTrue(parsed.runs.allSatisfy { $0.imageURL == nil })
        XCTAssertTrue(String(parsed.characters).contains("relative anchor reference web"))
    }

    func testChatAndGuideRepliesKeepTheirLinks() throws {
        let parsed = try PhoneMarkdownParser(plainTextUnopenableLinks: false).attributedString(for: source)

        XCTAssertGreaterThan(parsed.runs.compactMap { $0.link }.count, 1)
    }
}
