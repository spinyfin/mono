import Foundation

/// Five owner-facing sections, with an exact option label and reason. Legacy
/// text is left visible if it does not satisfy the complete presentation shape.
public struct FindingDecisionExplanation: Equatable {
    public static let headings = [
        "What this question is asking", "What the finding wants",
        "What the scope increase would be", "What happens if you drop it", "Recommendation"
    ]
    public let parts: [String]
    public let choice: String
    public let reason: String
    public let details: String?

    public init?(_ text: String, choices: [String]) {
        let labels = Self.headings.map { "\($0):" } + ["Details:"]
        var parts: [String] = []
        var lines: [String] = []
        var next = 0
        for line in text.components(separatedBy: .newlines) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if next < labels.count, trimmed == labels[next] {
                if next == 0 {
                    guard lines.allSatisfy({ $0.trimmingCharacters(in: .whitespaces).isEmpty }) else { return nil }
                } else {
                    parts.append(lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines))
                }
                next += 1
                lines = []
            } else {
                if next < labels.count, labels.contains(trimmed) { return nil }
                lines.append(line)
            }
        }
        parts.append(lines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines))
        guard next >= 5, parts.prefix(5).allSatisfy({ !$0.isEmpty }) else { return nil }
        let recommendation = parts[4].split(separator: "\n", maxSplits: 1).map(String.init)
        guard recommendation.count == 2 else { return nil }
        let choice = recommendation[0].trimmingCharacters(in: .whitespacesAndNewlines)
        let reason = recommendation[1].trimmingCharacters(in: .whitespacesAndNewlines)
        guard choices.contains(choice), !reason.isEmpty else { return nil }
        self.parts = Array(parts.prefix(4))
        self.choice = choice
        self.reason = reason
        details = parts.count > 5 ? parts[5] : nil
    }
}
