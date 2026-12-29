import Foundation

/// String-only question presentation rules shared by the Mac and phone clients.
public enum OwnerQuestionPresentation {
    public static func stoppedReason(questionID: String, forwardedRewrite: Bool, runSummary: String?) -> String? {
        guard questionID.hasPrefix("oq_incomplete_"), !forwardedRewrite else { return nil }
        guard let runSummary, !runSummary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        else { return "The worker gave no reason" }
        return runSummary
    }

    public static func prLabel(number: Int?) -> String {
        number.map { "PR #\($0)" } ?? "Pull request"
    }

    /// Link repository paths to the PR head; descriptive labels remain plain text.
    public static func fileURL(path: String, prURL: String?) -> URL? {
        let parts = path.split(separator: "/", omittingEmptySubsequences: false)
        guard !path.isEmpty, !path.contains(where: { $0.isWhitespace }),
            !parts.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }),
            path.contains("/") || path.contains("."),
            let prURL, var components = URLComponents(string: prURL),
            components.scheme?.lowercased() == "https", components.host != nil
        else { return nil }
        let prParts = components.path.split(separator: "/")
        guard prParts.count == 4, prParts[2] == "pull", Int(prParts[3]) != nil else { return nil }
        components.path = "/\(prParts[0])/\(prParts[1])/blob/refs/pull/\(prParts[3])/head/" + path
        components.query = nil
        components.fragment = nil
        return components.url
    }

    public static func yesNoLabels(yes: String?, no: String?, waitsForPerson: Bool = false) -> (yes: String, no: String) {
        if let yes, let no, !yes.isEmpty, !no.isEmpty { return (yes, no) }
        return ("Yes", waitsForPerson ? "No, wait" : "No")
    }

    public static func recommendedChoice(explanation: String, choices: [String], yes: String?, no: String?) -> String? {
        FindingDecisionExplanation(explanation, choices: choices)?.choice
            ?? OperatorQuestionExplanation(explanation, yesLabel: yes, noLabel: no, choices: choices)?
                .recommendedOption(among: choices)
    }

    public static func recommendedYesNo(explanation: String, yes: String?, no: String?, waitsForPerson: Bool) -> String? {
        let headings = yesNoLabels(yes: yes, no: no)
        let labels = yesNoLabels(yes: yes, no: no, waitsForPerson: waitsForPerson)
        let recommended = OperatorQuestionExplanation(explanation, yesLabel: yes, noLabel: no)?
            .recommendedOption(among: [headings.yes, headings.no])
        switch recommended {
        case headings.yes?: return labels.yes
        case headings.no?: return labels.no
        default: return nil
        }
    }
}
