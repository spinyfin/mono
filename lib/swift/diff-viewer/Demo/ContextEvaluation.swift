import DiffHighlighting
import DiffModel
import Foundation

enum ContextEvaluation {
    struct Sample: Decodable, Sendable {
        let language: String
        let commit: String
        let pr: Int
        let path: String
        let old: String
        let new: String
        let patch: String
        let hunks: [Int]
    }

    struct Measurement: Encodable {
        let language: String
        let commit: String
        let pr: Int
        let path: String
        let hunk: Int
        let budget: Int
        let patchLines: Int
        let addedLines: Int
        let pieces: Int
        let baselineCompletePieces: Int
        let completePieces: Int
    }

    @MainActor
    static func run(_ options: DemoOptions) throws {
        let input = try Data(contentsOf: options.inputs[0])
        var result: Result<Data, Error>?
        Task {
            result = await Task.detached { try await evaluate(input) }.result
        }
        while result == nil { RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01)) }
        let data = try result!.get()
        if let output = options.output {
            try data.write(to: output)
        } else {
            FileHandle.standardOutput.write(data)
        }
    }

    private static func evaluate(_ input: Data) async throws -> Data {
        let samples = try JSONDecoder().decode([Sample].self, from: input)
        let parser = FullFileHighlighter()
        var measurements: [Measurement] = []
        for sample in samples {
            guard let language = HighlightLanguage(rawValue: sample.language) else {
                throw DemoError(message: "unsupported corpus language: \(sample.language)")
            }
            let old = Data(sample.old.utf8)
            let new = Data(sample.new.utf8)
            let document = DiffDocument(patch: Data(sample.patch.utf8))
            guard document.files.count == 1, let file = document.files.first else {
                throw DemoError(message: "corpus sample must contain one file: \(sample.path)")
            }
            guard file.error == nil, sample.hunks.allSatisfy(file.hunks.indices.contains) else {
                throw DemoError(message: "corpus patch rejected: \(sample.path), parsed \(file.hunks.count) hunks, error \(String(describing: file.error))")
            }
            guard let contents = DiffContextContents.make(old: old, new: new, file: file) else {
                throw DemoError(message: "corpus contents rejected: \(sample.path)")
            }
            let oldSyntax = try await parser.highlight(contents: old, language: language)
            let newSyntax = try await parser.highlight(contents: new, language: language)
            for hunkIndex in sample.hunks {
                let hunk = file.hunks[hunkIndex]
                for budget in [12, 20, 30] {
                    let oldChanged = hunk.lines.filter { $0.kind == .deletion }.compactMap(\.oldLineNumber)
                    let newChanged = hunk.lines.filter { $0.kind == .addition }.compactMap(\.newLineNumber)
                    let oldWindows = oldSyntax.context?.ranges(changed: runs(oldChanged), lineBudget: budget) ?? []
                    let newWindows = newSyntax.context?.ranges(changed: runs(newChanged), lineBudget: budget) ?? []
                    var expansion = DiffFileExpansion(contents: contents)
                    expansion.open(DiffContextWindows(old: oldWindows, new: newWindows))
                    let added = expansion.revealed.reduce(0) { $0 + $1.fromAbove + $1.fromBelow }
                    let allLines = file.hunks.flatMap(\.lines)
                    let baselineOld = Set(allLines.compactMap(\.oldLineNumber))
                    let baselineNew = Set(allLines.compactMap(\.newLineNumber))
                    var oldVisible = baselineOld
                    var newVisible = baselineNew
                    for (index, gap) in expansion.gaps.enumerated() where expansion.revealed[index].isOpen {
                        oldVisible.formUnion(gap.oldStart..<(gap.oldStart + gap.count))
                        newVisible.formUnion(gap.newStart..<(gap.newStart + gap.count))
                    }
                    let baselineComplete = coverage(oldSyntax.context, changed: runs(oldChanged), visible: baselineOld).complete
                        + coverage(newSyntax.context, changed: runs(newChanged), visible: baselineNew).complete
                    let oldCoverage = coverage(oldSyntax.context, changed: runs(oldChanged), visible: oldVisible)
                    let newCoverage = coverage(newSyntax.context, changed: runs(newChanged), visible: newVisible)
                    measurements.append(Measurement(
                        language: sample.language, commit: sample.commit, pr: sample.pr, path: sample.path,
                        hunk: hunkIndex, budget: budget, patchLines: hunk.lines.count, addedLines: added,
                        pieces: oldCoverage.total + newCoverage.total,
                        baselineCompletePieces: baselineComplete,
                        completePieces: oldCoverage.complete + newCoverage.complete))
                }
            }
        }
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        return try encoder.encode(measurements)
    }

    private static func runs(_ numbers: [Int]) -> [Range<Int>] {
        SyntaxContext.merge(numbers.map { $0..<($0 + 1) })
    }

    private static func coverage(_ context: SyntaxContext?, changed: [Range<Int>],
                                 visible: Set<Int>) -> (total: Int, complete: Int) {
        var total = 0
        var complete = 0
        for change in changed {
            guard let context, !context.errors.contains(where: { $0.overlaps(change) }),
                  let piece = context.nodes.filter({
                      $0.lines.lowerBound <= change.lowerBound && $0.lines.upperBound >= change.upperBound
                  }).min(by: { $0.lines.count < $1.lines.count }) else { continue }
            total += 1
            if piece.lines.allSatisfy(visible.contains) { complete += 1 }
        }
        return (total, complete)
    }
}
