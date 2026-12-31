import Foundation

/// The question asked when a design's plan reviews are not converging, split
/// into the decision and the reasoning behind it.
///
/// It reads the explanation text the engine writes, so a question that is
/// already waiting for an answer splits the same way as a new one. The choices
/// themselves are untouched.
public struct StuckPlanQuestion: Equatable, Sendable {
    public struct Passage: Equatable, Sendable, Identifiable {
        public enum Kind: Int, Sendable {
            // In the order the engine writes them.
            case cause, history, cost, approach, tradeoff, droppedRequirement, noApproach, findings
        }

        public let kind: Kind
        public let heading: String
        /// Markdown.
        public let text: String
        public var id: Kind { kind }
        public var startsCollapsed: Bool { kind == .history || kind == .cost || kind == .findings }
    }

    public struct ChoiceEffect: Equatable, Sendable {
        public let choice: String
        public let text: String
    }

    static let genericHeadline = "The plan is stuck. How should it proceed?"

    /// A short, complete question.
    public let headline: String
    public let recommended: String
    public let why: String?
    public let givesUp: String?
    /// The supporting reasoning, minus whatever `why` and `givesUp` already show.
    public let passages: [Passage]
    public let choiceEffects: [ChoiceEffect]
    /// Details text that is not the list of open findings.
    public let otherDetails: String?

    public init?(questionText: String, explanation: String, choices: [String]) {
        guard !choices.isEmpty,
              let parsed = OperatorQuestionExplanation(explanation, choices: choices),
              !parsed.consequences.isEmpty,
              let context = Context(parsed.context),
              let recommended = parsed.recommendedOption(among: choices)
        else { return nil }
        self.recommended = recommended
        choiceEffects = parsed.consequences.map { ChoiceEffect(choice: $0.label, text: $0.text) }

        // Cards written before the engine asked for short versions carry a
        // headline that stops mid-sentence; it is replaced, never shown.
        headline = questionText.hasPrefix("The plan is stuck. ") ? questionText : Self.genericHeadline

        var passages = context.passages
        func take(_ kind: Passage.Kind) -> String? {
            guard let index = passages.firstIndex(where: { $0.kind == kind }) else { return nil }
            return passages.remove(at: index).text
        }
        let lines = parsed.recommendation.components(separatedBy: .newlines)
        func line(_ label: String) -> String? {
            lines.first { $0.hasPrefix(label) }.map { String($0.dropFirst(label.count)) }
        }
        if let short = line("Why: ") {
            why = short
            givesUp = line("What you give up: ")
        } else if recommended == "Use simpler approach", passages.contains(where: { $0.kind == .approach }) {
            why = take(.approach)
            givesUp = take(.tradeoff)
        } else if let none = take(.noApproach) {
            why = none
            givesUp = nil
        } else if context.cannotApplyApproach {
            why = "This design is finished, so the simpler approach below cannot be applied from this card."
            givesUp = nil
        } else {
            why = nil
            givesUp = nil
        }

        let (findings, otherDetails) = Self.openFindings(parsed.details)
        if let findings { passages.append(findings) }
        self.passages = passages
        self.otherDetails = otherDetails
    }

    private static func openFindings(_ details: String?) -> (Passage?, String?) {
        let header = "Open findings:"
        guard let details, details.hasPrefix(header) else { return (nil, details) }
        let list = details.dropFirst(header.count).trimmingCharacters(in: .whitespacesAndNewlines)
        let count = list.components(separatedBy: .newlines).filter { $0.hasPrefix("- ") }.count
        guard count > 0 else { return (nil, list.isEmpty ? nil : details) }
        return (Passage(kind: .findings, heading: "Open findings (\(count))", text: list), nil)
    }

    private struct Context {
        var passages: [Passage] = []
        var cannotApplyApproach = false

        private static let labels: [(label: String, kind: Passage.Kind, heading: String)] = [
            ("Why the plan is stuck: ", .cause, "Why the plan is stuck"),
            ("Across reviews: ", .history, "History across reviews"),
            ("Is the requirement worth its cost? ", .cost, "Is the requirement worth its cost?"),
            ("Simpler approach: ", .approach, "Simpler approach"),
            ("Tradeoff: ", .tradeoff, "Tradeoff"),
            ("Requirement to drop: ", .droppedRequirement, "Requirement to drop"),
            ("No better approach proposed: ", .noApproach, "No better approach proposed"),
        ]

        init?(_ text: String) {
            var current: (kind: Passage.Kind, heading: String, lines: [String])?
            func flush() {
                guard let current else { return }
                let body = current.lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
                passages.append(Passage(kind: current.kind, heading: current.heading, text: body))
            }
            for line in text.components(separatedBy: .newlines) {
                // A label only counts in its own place, so a passage that
                // happens to begin a line with an earlier label stays whole.
                if let match = Self.labels.first(where: { line.hasPrefix($0.label) }),
                   current.map({ match.kind.rawValue > $0.kind.rawValue }) ?? (match.kind == .cause) {
                    flush()
                    current = (match.kind, match.heading, [String(line.dropFirst(match.label.count))])
                } else if line == "This cannot be applied from this card because the design is finished." {
                    cannotApplyApproach = true
                } else if current != nil {
                    current?.lines.append(line)
                } else if !line.trimmingCharacters(in: .whitespaces).isEmpty {
                    return nil
                }
            }
            flush()
            let kinds = Set(passages.map(\.kind))
            guard kinds.isSuperset(of: [.cause, .history, .cost]) else { return nil }
        }
    }
}
