import DiffCommenting
import DiffModel
import XCTest

/// A backend that implements only what the protocol requires.
@MainActor
private final class RequiredOnlyBackend: DiffCommentBackend {
    func actions(for place: DiffCommentPlace) -> [DiffCommentAction] { [] }
    func conversations() -> AsyncStream<[DiffConversation]> { AsyncStream { $0.finish() } }
    func submit(_ submission: DiffCommentSubmission) async throws {}
    func reply(_ text: String, to conversation: DiffConversation.ID) async throws {}
}

@MainActor
final class DiffCommentingTests: XCTestCase {
    private let file = DiffFileID(oldPath: "a.txt", newPath: "a.txt")

    private func place(_ first: Int, _ last: Int, _ text: String, side: DiffSide = .new) -> DiffCommentPlace {
        DiffCommentPlace(
            range: DiffLineRange(
                first: DiffLineAddress(file: file, side: side, lineNumber: first),
                last: DiffLineAddress(file: file, side: side, lineNumber: last))!,
            text: text)
    }

    private func kinds(_ lines: [DiffCommentEditLine]) -> String {
        lines.map { line in
            switch line.kind {
            case .unchanged: " " + line.text
            case .removed: "-" + line.text
            case .added: "+" + line.text
            }
        }.joined(separator: "|")
    }

    // MARK: The edited copy of the lines

    func testAnEditedCopyIsShownAsRemovedThenAddedLinesAroundWhatStayed() {
        let lines = DiffCommentEdit.lines(from: "let a = 1\nlet b = 2\nreturn a", to: "let a = 1\nlet b = 3\nreturn a")
        XCTAssertEqual(kinds(lines), " let a = 1|-let b = 2|+let b = 3| return a")
    }

    func testAnEditedCopyCanAddAndDropWholeLines() {
        XCTAssertEqual(kinds(DiffCommentEdit.lines(from: "a\nb", to: "a\nb\nc")), " a| b|+c")
        XCTAssertEqual(kinds(DiffCommentEdit.lines(from: "a\nb\nc", to: "a\nc")), " a|-b| c")
        XCTAssertEqual(kinds(DiffCommentEdit.lines(from: "a", to: "")), "-a")
        XCTAssertEqual(kinds(DiffCommentEdit.lines(from: "a\n", to: "a")), " a|-")
    }

    func testAnUnchangedCopyHasNoChangedLines() {
        let lines = DiffCommentEdit.lines(from: "a\nb", to: "a\nb")
        XCTAssertEqual(lines.map(\.kind), [.unchanged, .unchanged])
    }

    // MARK: Markdown blocks

    func testFencedCodeIsSplitFromProse() {
        let blocks = DiffCommentTextBlock.blocks(of: "Try this:\n\n```swift\nlet a = 1\n\nlet b = 2\n```\nThen run it.")
        XCTAssertEqual(blocks, [.prose("Try this:"), .code("let a = 1\n\nlet b = 2"), .prose("Then run it.")])
    }

    func testAFenceStillBeingWrittenRunsToTheEnd() {
        XCTAssertEqual(DiffCommentTextBlock.blocks(of: "Like so\n```\nlet a"), [.prose("Like so"), .code("let a")])
        XCTAssertEqual(DiffCommentTextBlock.blocks(of: ""), [])
        XCTAssertEqual(DiffCommentTextBlock.blocks(of: "one\ntwo"), [.prose("one\ntwo")])
    }

    // MARK: Places

    func testAPlaceIsFoundOnlyWhereEveryLineStillHasItsText() {
        let current = [3: "alpha", 4: "beta"]
        func line(_ address: DiffLineAddress) -> DiffCommentLine {
            XCTAssertEqual(address.file, file)
            XCTAssertEqual(address.side, .new)
            return current[address.lineNumber].map { .text($0) } ?? .absent
        }
        XCTAssertEqual(DiffCommentPlacement.resolve(place(3, 4, "alpha\nbeta"), line: line), .placed)
        XCTAssertEqual(DiffCommentPlacement.resolve(place(3, 4, "alpha\nBETA"), line: line), .missing)
        XCTAssertEqual(DiffCommentPlacement.resolve(place(4, 5, "beta\ngamma"), line: line), .missing)
        // The text must cover exactly the lines of the range.
        XCTAssertEqual(DiffCommentPlacement.resolve(place(3, 4, "alpha"), line: line), .missing)
    }

    func testAPlaceIsUndecidedWhileALineCannotBeReadUnlessAnotherLineAlreadyDiffers() {
        func line(_ address: DiffLineAddress) -> DiffCommentLine {
            address.lineNumber == 1 ? .text("alpha") : .unknown
        }
        XCTAssertEqual(DiffCommentPlacement.resolve(place(1, 2, "alpha\nbeta"), line: line), .unknown)
        XCTAssertEqual(DiffCommentPlacement.resolve(place(1, 2, "other\nbeta"), line: line), .missing)
    }

    func testACRLFPlaceSplitsOnLFAndKeepsCRAsLineContent() {
        let current = [3: "alpha\r", 4: "beta\r"]
        func line(_ address: DiffLineAddress) -> DiffCommentLine {
            current[address.lineNumber].map { .text($0) } ?? .absent
        }
        XCTAssertEqual(place(3, 4, "alpha\r\nbeta\r").lines, ["alpha\r", "beta\r"])
        XCTAssertEqual(DiffCommentPlacement.resolve(place(3, 4, "alpha\r\nbeta\r"), line: line), .placed)
        XCTAssertEqual(DiffCommentPlacement.resolve(place(3, 4, "alpha\nbeta"), line: line), .missing)
    }

    func testAnEditedCopyTreatsACROnlyDifferenceAsUnchangedDistinctLines() {
        let lines = DiffCommentEdit.lines(from: "a\r\nb\r", to: "a\nb")
        XCTAssertEqual(lines.map(\.kind), [.unchanged, .unchanged])
        XCTAssertEqual(lines.map(\.text), ["a", "b"])
        let changed = DiffCommentEdit.lines(from: "a\r\nb\r", to: "a\r\nc\r")
        XCTAssertEqual(kinds(changed), " a|-b|+c")
    }

    func testACRLFMessageKeepsItsFencedCode() {
        let markdown = "Try this:\r\n```swift\r\nlet a = 1\r\n```\r\nDone"
        XCTAssertEqual(
            DiffCommentTextBlock.blocks(of: markdown),
            [.prose("Try this:"), .code("let a = 1"), .prose("Done")])
    }

    func testAPlaceAsksForTheSideItWasWrittenOn() {
        var asked: [DiffLineAddress] = []
        _ = DiffCommentPlacement.resolve(place(7, 8, "a\nb", side: .old)) { address in
            asked.append(address)
            return .text(address.lineNumber == 7 ? "a" : "b")
        }
        XCTAssertEqual(asked, [
            DiffLineAddress(file: file, side: .old, lineNumber: 7),
            DiffLineAddress(file: file, side: .old, lineNumber: 8),
        ])
    }

    // MARK: Drafts

    func testTheMemoryStoreKeepsOneDraftPerTargetInTheOrderTheyWereStarted() {
        let store = DiffCommentMemoryDrafts()
        let first = DiffCommentDraft.Target.place(place(1, 1, "a"))
        let second = DiffCommentDraft.Target.reply(conversation: "c1")
        store.save(DiffCommentDraft(target: first, action: "note", message: "one"))
        store.save(DiffCommentDraft(target: second, message: "two"))
        store.save(DiffCommentDraft(target: first, action: "note", message: "one, again"))
        XCTAssertEqual(store.drafts().map(\.message), ["one, again", "two"])
        XCTAssertEqual(store.draft(for: second)?.message, "two")
        store.removeDraft(for: first)
        XCTAssertEqual(store.drafts().map(\.target), [second])
        XCTAssertNil(store.draft(for: first))
        store.removeDraft(for: first)
        XCTAssertEqual(store.drafts().count, 1)
    }

    func testADraftIsEmptyUntilSomethingIsWrittenOrTheLinesAreEdited() {
        let target = DiffCommentDraft.Target.place(place(1, 1, "a"))
        XCTAssertTrue(DiffCommentDraft(target: target).isEmpty)
        XCTAssertTrue(DiffCommentDraft(target: target, action: "note", message: " \n").isEmpty)
        XCTAssertFalse(DiffCommentDraft(target: target, message: "x").isEmpty)
        XCTAssertFalse(DiffCommentDraft(target: target, editedLines: "b").isEmpty)
    }

    // MARK: Optional operations

    func testABackendThatImplementsOnlyTheRequiredPartsSupportsNoOptionalOperation() async {
        let backend = RequiredOnlyBackend()
        let message = DiffCommentMessage(id: "m", author: "A", date: Date(timeIntervalSince1970: 0), markdown: "x")
        let conversation = DiffConversation(id: "c", place: place(1, 1, "a"), messages: [message])
        XCTAssertEqual(backend.operations(for: conversation, message: nil), [])
        XCTAssertEqual(backend.operations(for: conversation, message: message), [])
        for operation in [
            { try await backend.edit("m", in: "c", to: "y") },
            { try await backend.delete("m", in: "c") },
            { try await backend.setResolved(true, conversation: "c") },
        ] as [@MainActor () async throws -> Void] {
            do {
                try await operation()
                XCTFail("an unsupported operation did not fail")
            } catch {
                XCTAssertEqual(error as? DiffCommentError, .unsupported)
            }
        }
    }
}
