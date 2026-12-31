import DiffModel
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
}

struct ReviewSample: Sendable, Identifiable {
    let fixture: ReviewFixture
    let document: DiffDocument
    let files: [String: DiffDocument]
    let keyLines: [String: DiffDocument]
    let sources: SourceSnapshot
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
                keys[passage.id] = try KeyExcerpt.make(passage: passage, document: document, sources: sources)
            }
            return ReviewSample(fixture: fixture, document: document, files: files, keyLines: keys, sources: sources)
        }
    }
}

struct PrototypeError: Error, CustomStringConvertible {
    let description: String
    init(_ description: String) { self.description = description }
}
