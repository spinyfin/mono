import Foundation

/// Presentation convention within the existing explanation string, not a wire
/// format. Old or incomplete explanations remain visible verbatim.
public struct OperatorQuestionExplanation: Equatable {
    public let context: String
    /// Nil for a multiple-choice question, whose answers are option buttons
    /// rather than Yes/No.
    public let yes: String?
    public let no: String?
    /// What the two sections are called: "Yes" / "No" unless the engine named
    /// the question's options (for example "Split" / "Bypass limit").
    public let yesLabel: String
    public let noLabel: String
    public let recommendation: String
    public let details: String?

    public struct Consequence: Equatable {
        public let label: String
        public let text: String
    }
    public var consequences: [Consequence] = []

    /// The option the recommendation names, when it opens with one of `labels`
    /// ("Yes, to avoid duplicates." / "I recommend Bypass limit because …").
    /// `nil` when it names none, so the card marks nothing rather than guessing.
    public func recommendedOption(among labels: [String]) -> String? {
        var text = recommendation.trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "**", with: "")
        for lead in ["I recommend ", "Recommend: ", "Recommended: "] where text.lowercased().hasPrefix(lead.lowercased()) {
            text = String(text.dropFirst(lead.count))
        }
        let lowered = text.lowercased()
        let matches = labels.filter { label in
            let needle = label.lowercased()
            guard !needle.isEmpty, lowered.hasPrefix(needle) else { return false }
            let next = lowered.dropFirst(needle.count).first
            return next.map { !$0.isLetter && !$0.isNumber } ?? true
        }
        return matches.max { $0.count < $1.count }
    }

    private static let choiceHeadings = ["Context:", "Recommendation:", "Details:"]

    /// `yesLabel` / `noLabel` are the names the engine sent for a two-path
    /// question. An explanation written before the options were named still
    /// uses "Yes:" / "No:" sections, so those remain readable on such a
    /// question.
    public init?(_ explanation: String, yesLabel: String? = nil, noLabel: String? = nil, choices: [String] = []) {
        if !choices.isEmpty {
            // Older choice explanations have no per-button sections. Keep
            // their Context/Recommendation shape readable as before.
            let headings = ["Context:"] + choices.map { "\($0):" } + ["Recommendation:", "Details:"]
            if let parts = Self.choiceParts(explanation, headings: headings) {
                self = Self(choiceParts: parts, choices: choices, hasDetails: parts.count == headings.count)
                return
            }
            // Do not treat partial consequences as context on a malformed card.
            let decisionLines = explanation.components(separatedBy: .newlines)
                .prefix { $0.trimmingCharacters(in: .whitespaces) != "Details:" }
            if decisionLines.contains(where: { headings.dropFirst().dropLast(2).contains($0.trimmingCharacters(in: .whitespaces)) }) {
                return nil
            }
        }
        if let yesLabel, let noLabel,
           let named = Self(parsing: explanation, yesLabel: yesLabel, noLabel: noLabel, allowsChoiceShape: false) {
            self = named
            return
        }
        self.init(parsing: explanation, yesLabel: "Yes", noLabel: "No", allowsChoiceShape: true)
    }

    /// `allowsChoiceShape` is false for a two-path question: its explanation
    /// always has both option sections, so a Context-then-Recommendation text
    /// is not a valid reading of it (it is an older Yes/No explanation, which
    /// the caller retries with the default headings).
    private init?(parsing explanation: String, yesLabel: String, noLabel: String, allowsChoiceShape: Bool) {
        let yesNoHeadings = ["Context:", "\(yesLabel):", "\(noLabel):", "Recommendation:", "Details:"]
        // The second label tells the two shapes apart.
        let isChoice = explanation.components(separatedBy: .newlines)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .first(where: { yesNoHeadings.contains($0) && $0 != "Context:" }) == "Recommendation:"
        if isChoice && !allowsChoiceShape { return nil }
        let headings = isChoice ? Self.choiceHeadings : yesNoHeadings
        let required = headings.count - 1
        var parts: [String] = []
        var body: [String] = []
        var next = 0
        for line in explanation.components(separatedBy: .newlines) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if next < headings.count, trimmed == headings[next] {
                if next == 0 {
                    guard body.allSatisfy({ $0.trimmingCharacters(in: .whitespaces).isEmpty }) else {
                        return nil
                    }
                } else {
                    parts.append(body.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines))
                }
                body = []
                next += 1
            } else {
                // Reject malformed labels before Details; never discard or
                // interpret technical content inside Details.
                if next < headings.count, yesNoHeadings.contains(trimmed) { return nil }
                body.append(line)
            }
        }
        guard next >= required else { return nil }
        parts.append(body.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines))
        guard parts.prefix(required).allSatisfy({ !$0.isEmpty }) else { return nil }
        self.yesLabel = yesLabel
        self.noLabel = noLabel
        context = parts[0]
        if isChoice {
            yes = nil
            no = nil
            recommendation = parts[1]
        } else {
            yes = parts[1]
            no = parts[2]
            recommendation = parts[3]
        }
        details = parts.count == headings.count ? parts[required] : nil
    }

    private init(choiceParts parts: [String], choices: [String], hasDetails: Bool) {
        context = parts[0]
        yes = nil
        no = nil
        yesLabel = "Yes"
        noLabel = "No"
        consequences = zip(choices, parts.dropFirst()).map { Consequence(label: $0.0, text: $0.1) }
        recommendation = parts[choices.count + 1]
        details = hasDetails ? parts.last : nil
    }

    private static func choiceParts(_ explanation: String, headings: [String]) -> [String]? {
        var parts: [String] = []
        var body: [String] = []
        var next = 0
        for line in explanation.components(separatedBy: .newlines) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if next < headings.count, trimmed == headings[next] {
                let text = body.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
                if next == 0 {
                    guard text.isEmpty else { return nil }
                } else {
                    guard !text.isEmpty else { return nil }
                    parts.append(text)
                }
                body = []
                next += 1
            } else {
                if next < headings.count, headings.contains(trimmed) { return nil }
                body.append(line)
            }
        }
        guard next >= headings.count - 1 else { return nil }
        let text = body.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        guard next == headings.count || !text.isEmpty else { return nil }
        parts.append(text)
        return parts
    }
}
