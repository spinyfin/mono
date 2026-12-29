import BossQuestionExplanation

/// The parsers live in `lib/swift/question-explanation` so the iOS app can
/// show the same sections. Aliased here so this app keeps naming them
/// unqualified.
typealias OperatorQuestionExplanation = BossQuestionExplanation.OperatorQuestionExplanation
typealias FindingDecisionExplanation = BossQuestionExplanation.FindingDecisionExplanation
typealias OperatorQuestionSummaryText = BossQuestionExplanation.OperatorQuestionSummaryText

extension OperatorQuestionExplanation {
    /// Forwards the engine's two-path names as plain strings.
    init?(_ explanation: String, optionLabels: AnswerOptionLabels?, choices: [String] = []) {
        self.init(explanation, yesLabel: optionLabels?.yes, noLabel: optionLabels?.no, choices: choices)
    }
}
