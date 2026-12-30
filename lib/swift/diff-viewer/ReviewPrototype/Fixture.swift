import DiffModel
import Foundation

struct KeyRange: Decodable, Sendable {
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
    let keyRange: KeyRange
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
                let hunk = file.hunks[index]
                let indices = hunk.lines.indices.filter { lineIndex in
                    guard let number = hunk.lines[lineIndex].newLineNumber else { return false }
                    return passage.keyRange.start <= number && number <= passage.keyRange.end
                }
                guard let firstIndex = indices.first, let lastIndex = indices.last else {
                    throw PrototypeError("Key range misses \(passage.id)")
                }
                let excerpt = Array(hunk.lines[firstIndex...lastIndex])
                guard excerpt.contains(where: {
                    document.text(in: $0.byteRange)?.contains(passage.key) == true
                }) else { throw PrototypeError("Key range lost the selected code for \(passage.id)") }
                let oldPrefix = hunk.lines[..<firstIndex].filter { $0.kind != .addition }.count
                let newPrefix = hunk.lines[..<firstIndex].filter { $0.kind != .deletion }.count
                let oldCount = excerpt.filter { $0.kind != .addition }.count
                let newCount = excerpt.filter { $0.kind != .deletion }.count
                let oldStart = hunk.id.oldStart + oldPrefix
                let newStart = hunk.id.newStart + newPrefix
                var bytes = Data(document.bytes[file.rawByteRange.lowerBound..<first.headerByteRange.lowerBound])
                bytes.append(Data("@@ -\(oldStart),\(oldCount) +\(newStart),\(newCount) @@\n".utf8))
                for line in excerpt {
                    let start = line.byteRange.lowerBound - 1
                    var end = line.byteRange.upperBound
                    if end < document.bytes.count, document.bytes[end] == 13 { end += 1 }
                    if end < document.bytes.count, document.bytes[end] == 10 { end += 1 }
                    bytes.append(contentsOf: document.bytes[start..<end])
                    if line.hasNoFinalNewline {
                        bytes.append(Data("\\ No newline at end of file\n".utf8))
                    }
                }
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
