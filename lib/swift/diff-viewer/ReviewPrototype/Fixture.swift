import DiffModel
import DiffViewer
import Foundation

struct KeyRange: Decodable, Sendable {
    let path: String
    let start: Int
    let end: Int
}

struct Passage: Decodable, Identifiable, Sendable {
    let id: String
    let title: String
    let prose: String
    let summary: String
    let explanation: String
    let context: String
    let path: String
    let key: String
    let keyRanges: [KeyRange]
    let elsewhere: [SourceReference]
    let question: String
    let answer: String
    let request: String
}

struct SourceReference: Decodable, Sendable {
    let names: [String]
    let path: String
    let start: Int
    let end: Int
}

struct ReviewFixture: Decodable, Sendable {
    let number: Int
    let size: String
    let title: String
    let introduction: String
    let guideSource: String
    let passages: [Passage]
    let annotations: [NameExplanation]
}

struct NameExplanation: Decodable, Sendable, Identifiable {
    let id: String
    let name: String
    let value: String
    let meaning: String
    let definition: Definition
    let uses: [KeyRange]

    struct Definition: Decodable, Sendable {
        let path: String
        let line: Int
        let text: String
    }

    func marks(in document: DiffDocument) -> [DiffAnnotation] {
        document.files.flatMap { file in
            let ranges = uses.filter { $0.path == file.id.newPath }
            return file.hunks.flatMap(\.lines).flatMap { line -> [DiffAnnotation] in
                guard let number = line.newLineNumber,
                      ranges.contains(where: { $0.start <= number && number <= $0.end }),
                      let address = line.address(in: file.id, side: .new),
                      let text = document.text(in: line.byteRange) else { return [] }
                // Word boundaries avoid marking a short name inside a longer one.
                let pattern = "\\b" + NSRegularExpression.escapedPattern(for: name) + "\\b"
                guard let regex = try? NSRegularExpression(pattern: pattern) else { return [] }
                return regex.matches(in: text, range: NSRange(text.startIndex..., in: text)).map {
                    DiffAnnotation(id: id, address: address, range: $0.range.location..<NSMaxRange($0.range))
                }
            }
        }
    }
}

/// Exact originals at the pinned base of each sample change. Added files have
/// an empty base; the patch retains their absent old-side identity.
struct OriginalFiles: Decodable, DiffContentProvider {
    let commit: String
    let files: [String: String]

    func contents(for file: DiffFileID, needing sides: DiffSides) async throws -> DiffFileContents {
        DiffFileContents(old: try base(for: file))
    }

    func base(for file: DiffFileID) throws -> Data {
        guard let path = file.oldPath ?? file.newPath, let text = files[path] else {
            throw PrototypeError("Missing original file: \(file)")
        }
        return Data(text.utf8)
    }

    func complete(_ document: DiffDocument) throws -> DiffDocument {
        let result = try DiffDocument(files: document.files.map { file in
            let start = file.hunks.first?.headerByteRange.lowerBound ?? file.rawByteRange.upperBound
            return DiffFileInput(oldPath: file.id.oldPath, newPath: file.id.newPath, status: file.status,
                source: .patchWithBase(String(decoding: document.bytes[start..<file.rawByteRange.upperBound], as: UTF8.self),
                                       base: try base(for: file.id)))
        })
        guard result.files.allSatisfy({ $0.hasCompleteContents && $0.baseRejection == nil }) else {
            let failures = result.files.filter { !$0.hasCompleteContents }.map {
                "\($0.id): \($0.error ?? $0.baseRejection ?? "incomplete contents")"
            }
            throw PrototypeError("Original files do not match patch: \(failures)")
        }
        return result
    }
}

struct ReviewSample: Sendable, Identifiable {
    let fixture: ReviewFixture
    let document: DiffDocument
    let files: [String: DiffDocument]
    let keyLines: [String: DiffDocument]
    let sources: SourceSnapshot
    let originals: OriginalFiles
    let annotations: [UUID: [DiffAnnotation]]
    var id: Int { fixture.number }
    var paths: [String] { document.files.map { $0.id.newPath ?? $0.id.oldPath ?? "" } }
    var uncovered: [String] {
        paths.filter { path in
            !fixture.passages.contains { $0.path == path || $0.keyRanges.contains { $0.path == path } }
        }
    }

    static func load(from directory: URL) throws -> [ReviewSample] {
        try [5800, 2886, 2860].map { number in
            let fixture = try JSONDecoder().decode(ReviewFixture.self, from: Data(
                contentsOf: directory.appendingPathComponent("\(number).json")))
            let data = try Data(contentsOf: directory.appendingPathComponent("\(number).patch"))
            let document = DiffDocument(patch: data)
            let originals = try JSONDecoder().decode(OriginalFiles.self, from: Data(
                contentsOf: directory.appendingPathComponent("\(number)-originals.json")))
            let complete = try originals.complete(document)
            guard !document.files.isEmpty, document.files.allSatisfy({ $0.error == nil }) else {
                throw PrototypeError("Invalid patch for PR #\(number)")
            }
            var files: [String: DiffDocument] = [:]
            var keys: [String: DiffDocument] = [:]
            for file in document.files {
                let path = file.id.newPath ?? file.id.oldPath ?? ""
                files[path] = DiffDocument(patch: Data(document.bytes[file.rawByteRange]))
            }
            let sources = try JSONDecoder().decode(SourceSnapshot.self, from: Data(
                contentsOf: directory.appendingPathComponent("\(number)-sources.json")))
            for passage in fixture.passages {
                keys[passage.id] = try KeyExcerpt.make(passage: passage, document: complete, sources: sources)
            }
            let annotations = Dictionary(uniqueKeysWithValues: ([document] + Array(files.values) + Array(keys.values)).map {
                doc in (doc.snapshotID, fixture.annotations.flatMap { $0.marks(in: doc) })
            })
            return ReviewSample(fixture: fixture, document: document, files: files, keyLines: keys, sources: sources,
                                originals: originals, annotations: annotations)
        }
    }
}

struct PrototypeError: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}
