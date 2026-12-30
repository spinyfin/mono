import DiffModel
import Foundation

struct Passage: Decodable, Identifiable, Sendable {
    let id: String
    let title: String
    let prose: String
    let summary: String
    let explanation: String
    let context: String
    let path: String
    let key: String
    let question: String
    let answer: String
    let request: String
}

struct ReviewFixture: Decodable, Sendable {
    let number: Int
    let size: String
    let title: String
    let introduction: String
    let guideSource: String
    let passages: [Passage]
}

struct ReviewSample: Sendable, Identifiable {
    let fixture: ReviewFixture
    let document: DiffDocument
    let files: [String: DiffDocument]
    let keyLines: [String: DiffDocument]
    var id: Int { fixture.number }
    var paths: [String] { document.files.map { $0.id.newPath ?? $0.id.oldPath ?? "" } }
    var uncovered: [String] { paths.filter { path in !fixture.passages.contains { $0.path == path } } }

    static func load(from directory: URL) throws -> [ReviewSample] {
        try [5800, 2886, 2860].map { number in
            let fixture = try JSONDecoder().decode(ReviewFixture.self, from: Data(
                contentsOf: directory.appendingPathComponent("\(number).json")))
            let data = try Data(contentsOf: directory.appendingPathComponent("\(number).patch"))
            let document = DiffDocument(patch: data)
            guard !document.files.isEmpty, document.files.allSatisfy({ $0.error == nil }) else {
                throw PrototypeError("Invalid patch for PR #\(number)")
            }
            var files: [String: DiffDocument] = [:]
            var keys: [String: DiffDocument] = [:]
            for file in document.files {
                let path = file.id.newPath ?? file.id.oldPath ?? ""
                files[path] = DiffDocument(patch: Data(document.bytes[file.rawByteRange]))
            }
            for passage in fixture.passages {
                guard let file = document.files.first(where: {
                    ($0.id.newPath ?? $0.id.oldPath) == passage.path
                }), let first = file.hunks.first,
                let index = file.hunks.firstIndex(where: { hunk in
                    hunk.lines.contains { document.text(in: $0.byteRange)?.contains(passage.key) == true }
                }) else { throw PrototypeError("Missing key lines for \(passage.id)") }
                let start = file.hunks[index].headerByteRange.lowerBound
                let end = index + 1 < file.hunks.count
                    ? file.hunks[index + 1].headerByteRange.lowerBound : file.rawByteRange.upperBound
                var bytes = Data(document.bytes[file.rawByteRange.lowerBound..<first.headerByteRange.lowerBound])
                bytes.append(contentsOf: document.bytes[start..<end])
                keys[passage.id] = DiffDocument(patch: bytes)
            }
            return ReviewSample(fixture: fixture, document: document, files: files, keyLines: keys)
        }
    }
}

struct PrototypeError: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}
