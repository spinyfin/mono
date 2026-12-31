import DiffModel
import Foundation

enum FixtureVerification {
    static func check(_ passage: Passage, sample: ReviewSample, excerpt: DiffDocument) throws {
        for range in passage.keyRanges {
            guard let file = excerpt.files.first(where: { $0.id.newPath == range.path }),
                  let hunk = file.hunks.first(where: { $0.id.newStart == range.start }),
                  hunk.lines.compactMap(\.newLineNumber) == Array(range.start...range.end) else {
                throw PrototypeError("Excerpt lost original lines for \(passage.id): \(range.path):\(range.start)")
            }
            for line in hunk.lines {
                if let number = line.newLineNumber {
                    guard excerpt.text(in: line.byteRange) == sample.sources.line(path: range.path, number: number) else {
                        throw PrototypeError("Excerpt changed source text at \(range.path):\(number)")
                    }
                }
            }
        }
        let visible = String(decoding: excerpt.bytes, as: UTF8.self)
        for reference in passage.elsewhere {
            guard passage.explanation.localizedCaseInsensitiveContains("elsewhere")
                || passage.explanation.contains("omitted") else {
                throw PrototypeError("Explain the off-excerpt reference in \(passage.id)")
            }
            for number in reference.start...reference.end {
                guard sample.sources.line(path: reference.path, number: number) != nil else {
                    throw PrototypeError("Unverified source reference: \(reference.path):\(number)")
                }
            }
        }
        let parsed = try ReviewMarkdownParser().attributedString(for: passage.explanation)
        for run in parsed.runs where run.inlinePresentationIntent?.contains(.code) == true {
            let name = String(parsed[run.range].characters).replacingOccurrences(of: "(...)", with: "")
            if visible.contains(name) { continue }
            let groundedElsewhere = passage.elsewhere.contains { reference in
                let text = reference.path + "\n" + (reference.start...reference.end).compactMap {
                    sample.sources.line(path: reference.path, number: $0)
                }.joined(separator: "\n")
                return reference.names.contains(name) && text.contains(name)
            }
            guard groundedElsewhere else {
                throw PrototypeError("Explanation name is absent from excerpt or an explained source reference: \(sample.id)/\(passage.id): \(name)")
            }
        }
    }

    static func markdown(_ samples: [ReviewSample]) throws {
        let identifier = try NSRegularExpression(pattern: #"\b(?:[A-Za-z][A-Za-z0-9]*[a-z][A-Z][A-Za-z0-9]*|[A-Za-z][A-Za-z0-9]*_[A-Za-z0-9_]+)\b"#)
        for sample in samples {
            let fixture = sample.fixture
            let texts = [fixture.title, fixture.introduction, fixture.guideSource] + fixture.passages.flatMap {
                [$0.title, $0.prose, $0.summary, $0.explanation, $0.context, $0.question, $0.answer, $0.request]
            }
            for source in texts {
                let parsed = try ReviewMarkdownParser().attributedString(for: source)
                guard !parsed.characters.contains("`") else {
                    throw PrototypeError("Literal Markdown delimiter in rendered fixture: \(source)")
                }
                for run in parsed.runs where run.inlinePresentationIntent?.contains(.code) != true {
                    let text = String(parsed[run.range].characters)
                    guard identifier.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)) == nil else {
                        throw PrototypeError("Fixture identifier lacks inline code: \(text)")
                    }
                }
            }
        }
        let formatting = try ReviewMarkdownParser().attributedString(for: "**Strong** *emphasis* [guide](https://example.com) `code`")
        guard formatting.runs.contains(where: { $0.inlinePresentationIntent?.contains(.stronglyEmphasized) == true }),
              formatting.runs.contains(where: { $0.inlinePresentationIntent?.contains(.emphasized) == true }),
              formatting.runs.contains(where: { $0.link != nil }),
              formatting.runs.contains(where: { $0.inlinePresentationIntent?.contains(.code) == true }) else {
            throw PrototypeError("Inline formatting lost a supported style")
        }
        print("PASS: fixture Markdown has no displayed backticks or unmarked identifiers; inline styles and source references verified")
    }
}
