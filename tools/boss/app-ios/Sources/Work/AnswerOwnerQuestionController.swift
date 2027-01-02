import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI

/// Coordinates answer buttons, confirmation, sending, and reconnect recovery
/// for owner questions on a work-item detail sheet.
@MainActor
@Observable
final class AnswerOwnerQuestionController {
    enum Phase: Equatable, Sendable {
        case idle
        case sending
        case sent
        case failed(String)
        case connectionLost
        /// `recorded` names the saved answer when it differs from ours.
        case alreadyAnswered(recorded: String?)
        case noLongerOpen
    }

    struct PendingConfirmation: Equatable, Sendable {
        let id: UUID
        let questionID: String
        let title: String
        let message: String
        let answer: Boss_Client_V1_OwnerQuestionAnswer
    }

    static let notSavedMessage = "Boss has not recorded your answer yet. You can try again."

    let rootID: String
    private let board: WorkBoardViewModel
    private(set) var hasCapability = false
    private(set) var phases: [String: Phase] = [:]
    private(set) var perItemSelections: [String: [String: String]] = [:]
    private(set) var pendingConfirmation: PendingConfirmation?
    private var inFlight: Set<String> = []
    private var consumedConfirmationIDs: Set<UUID> = []
    private var lastSubmitted: [String: Boss_Client_V1_OwnerQuestionAnswer] = [:]
    private var sentQuestions: [String: Boss_Client_V1_OwnerQuestion] = [:]

    init(rootID: String, board: WorkBoardViewModel) {
        self.rootID = rootID
        self.board = board
    }

    var isShowingConfirmation: Bool {
        get { pendingConfirmation != nil }
        set {
            if !newValue {
                pendingConfirmation = nil
            }
        }
    }

    func applyCapability(_ enabled: Bool) {
        hasCapability = enabled
    }

    func phase(for questionID: String) -> Phase {
        phases[questionID] ?? .idle
    }

    /// Questions an answer from this phone found already closed. Their block
    /// holds the only account of what happened, so it stays on screen after
    /// the live stream drops them.
    var closedAttemptQuestions: [Boss_Client_V1_OwnerQuestion] {
        phases.keys.sorted().compactMap { questionID in
            switch phase(for: questionID) {
            case .alreadyAnswered, .noLongerOpen: return sentQuestions[questionID]
            case .idle, .sending, .sent, .failed, .connectionLost: return nil
            }
        }
    }

    func selection(questionID: String, itemID: String) -> String? {
        perItemSelections[questionID]?[itemID]
    }

    func buttonsEnabled(for questionID: String) -> Bool {
        switch phase(for: questionID) {
        case .idle, .failed, .connectionLost: return hasCapability
        case .sending, .sent, .alreadyAnswered, .noLongerOpen: return false
        }
    }

    func setFindingChoice(questionID: String, itemID: String, choice: String) {
        guard buttonsEnabled(for: questionID) else { return }
        var next = perItemSelections[questionID] ?? [:]
        next[itemID] = choice
        perItemSelections[questionID] = next
    }

    func canSubmitFindings(_ question: Boss_Client_V1_OwnerQuestion) -> Bool {
        guard buttonsEnabled(for: question.questionID) else { return false }
        let selected = perItemSelections[question.questionID] ?? [:]
        return question.choiceItems.allSatisfy { selected[$0.id] != nil }
    }

    func choose(_ question: Boss_Client_V1_OwnerQuestion, label: String) {
        guard buttonsEnabled(for: question.questionID) else { return }
        sentQuestions[question.questionID] = question
        let answer = protoAnswer(for: question, label: label)
        if let effect = confirmationEffect(for: question, label: label) {
            pendingConfirmation = PendingConfirmation(
                id: UUID(),
                questionID: question.questionID,
                title: "Confirm this answer?",
                message: effect,
                answer: answer
            )
            return
        }
        Task { await send(questionID: question.questionID, answer: answer) }
    }

    func submitPrompt(_ question: Boss_Client_V1_OwnerQuestion, text: String) {
        let value = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard buttonsEnabled(for: question.questionID), !value.isEmpty else { return }
        sentQuestions[question.questionID] = question
        var answer = Boss_Client_V1_OwnerQuestionAnswer()
        answer.promptText = value
        Task { await send(questionID: question.questionID, answer: answer) }
    }

    func submitFindings(_ question: Boss_Client_V1_OwnerQuestion) {
        guard canSubmitFindings(question) else { return }
        sentQuestions[question.questionID] = question
        let selected = perItemSelections[question.questionID] ?? [:]
        var answer = Boss_Client_V1_OwnerQuestionAnswer()
        var perItem = Boss_Client_V1_OwnerQuestionPerItemAnswer()
        perItem.choices = selected
        answer.perItem = perItem
        if let effect = bulkConfirmationEffect(for: question, labels: Array(selected.values)) {
            pendingConfirmation = PendingConfirmation(
                id: UUID(),
                questionID: question.questionID,
                title: "Confirm this answer?",
                message: effect,
                answer: answer
            )
            return
        }
        Task { await send(questionID: question.questionID, answer: answer) }
    }

    func chooseBulk(_ question: Boss_Client_V1_OwnerQuestion, bulkLabel: String) {
        guard buttonsEnabled(for: question.questionID) else { return }
        sentQuestions[question.questionID] = question
        guard let index = question.bulkLabels.firstIndex(of: bulkLabel),
            question.choices.indices.contains(index)
        else { return }
        let choice = question.choices[index]
        var selected: [String: String] = [:]
        for item in question.choiceItems {
            selected[item.id] = choice
        }
        perItemSelections[question.questionID] = selected
        var answer = Boss_Client_V1_OwnerQuestionAnswer()
        var perItem = Boss_Client_V1_OwnerQuestionPerItemAnswer()
        perItem.choices = selected
        answer.perItem = perItem
        if let effect = confirmationEffect(for: question, label: choice)
            ?? confirmationEffect(for: question, label: bulkLabel)
        {
            pendingConfirmation = PendingConfirmation(
                id: UUID(),
                questionID: question.questionID,
                title: "Confirm this answer?",
                message: effect,
                answer: answer
            )
            return
        }
        Task { await send(questionID: question.questionID, answer: answer) }
    }

    /// Sends the captured confirmation. Dismissing the dialog clears
    /// `pendingConfirmation` before the button action runs, so the argument is
    /// authoritative and the consumed set guards against a double send.
    func confirm(_ pending: PendingConfirmation) async {
        guard consumedConfirmationIDs.insert(pending.id).inserted else { return }
        if pendingConfirmation?.id == pending.id {
            pendingConfirmation = nil
        }
        await send(questionID: pending.questionID, answer: pending.answer)
    }

    func cancelConfirmation() {
        pendingConfirmation = nil
    }

    func retry(_ question: Boss_Client_V1_OwnerQuestion) {
        guard let answer = lastSubmitted[question.questionID] else { return }
        Task { await send(questionID: question.questionID, answer: answer) }
    }

    /// A question that left the live stream while its reply was lost can no
    /// longer be answered. That does not show which answer closed it.
    func observeLiveQuestions(_ liveIDs: Set<String>, streamCaughtUp: Bool) {
        guard streamCaughtUp else { return }
        for (questionID, phase) in phases where phase == .connectionLost && !liveIDs.contains(questionID) {
            phases[questionID] = .noLongerOpen
        }
    }

    /// Reloads the item after a lost reply and reports whether each affected
    /// question is still open. Leaves the phase unchanged if the load fails, so
    /// a later reconnect tries again.
    func reconcileAfterUnknownOutcome() async {
        let unknown = phases.filter { $0.value == .connectionLost }.map(\.key)
        guard !unknown.isEmpty else { return }
        guard let item = try? await board.loadWorkItem(workItemID: rootID) else { return }
        let openIDs = Set(item.ownerQuestions.map(\.questionID))
        for questionID in unknown where phases[questionID] == .connectionLost {
            phases[questionID] = openIDs.contains(questionID) ? .failed(Self.notSavedMessage) : .noLongerOpen
        }
    }

    func applyCapturePhase(_ phase: Phase, questionID: String) {
        phases[questionID] = phase
    }

    func applyCaptureSelections(questionID: String, complete: Bool, items: [Boss_Client_V1_OwnerQuestionChoiceItem], choices: [String]) {
        guard complete, let first = choices.first else {
            perItemSelections[questionID] = [:]
            return
        }
        var selected: [String: String] = [:]
        for (index, item) in items.enumerated() {
            selected[item.id] = choices.indices.contains(index) ? choices[index] : first
        }
        perItemSelections[questionID] = selected
    }

    private func send(questionID: String, answer: Boss_Client_V1_OwnerQuestionAnswer) async {
        guard hasCapability, !inFlight.contains(questionID) else { return }
        inFlight.insert(questionID)
        lastSubmitted[questionID] = answer
        phases[questionID] = .sending
        defer { inFlight.remove(questionID) }
        do {
            let response = try await board.answerOwnerQuestion(questionID: questionID, answer: answer)
            switch response.outcome {
            case .accepted:
                phases[questionID] = .sent
            case .alreadyAnswered:
                // A retry after a lost reply lands here when the first attempt
                // was saved.
                if response.hasRecordedAnswer && response.recordedAnswer == answer {
                    phases[questionID] = .sent
                } else {
                    phases[questionID] = .alreadyAnswered(
                        recorded: response.hasRecordedAnswer ? describe(response.recordedAnswer, questionID: questionID) : nil
                    )
                }
            case .noLongerOpen:
                phases[questionID] = .noLongerOpen
            case .refused:
                phases[questionID] = .failed(response.detail.isEmpty ? "The engine refused this answer." : response.detail)
            case .unspecified, .UNRECOGNIZED:
                phases[questionID] = .failed("Update Boss iOS to see this reply.")
            }
        } catch let error as RPCError {
            switch error.code {
            case .unavailable, .cancelled, .deadlineExceeded, .unknown, .aborted:
                phases[questionID] = .connectionLost
                board.resume()
                Task { await reconcileAfterUnknownOutcome() }
            default:
                phases[questionID] = .failed(error.message)
            }
        } catch {
            phases[questionID] = .failed(error.localizedDescription)
        }
    }

    private func protoAnswer(for question: Boss_Client_V1_OwnerQuestion, label: String) -> Boss_Client_V1_OwnerQuestionAnswer {
        var answer = Boss_Client_V1_OwnerQuestionAnswer()
        switch question.kind {
        case .yesNo, .yesNoWait, .createPrerequisiteTask, .linkPrerequisiteTask:
            let labels = OwnerQuestionFormatting.yesNoLabels(for: question)
            answer.yesNo = label == labels.yes
        case .multipleChoice:
            answer.choice = label
        case .prompt:
            answer.promptText = label
        case .perItemChoice:
            var perItem = Boss_Client_V1_OwnerQuestionPerItemAnswer()
            var selected: [String: String] = [:]
            for item in question.choiceItems {
                selected[item.id] = label
            }
            perItem.choices = selected
            answer.perItem = perItem
        case .unspecified, .UNRECOGNIZED:
            answer.choice = label
        }
        return answer
    }

    private func describe(_ answer: Boss_Client_V1_OwnerQuestionAnswer, questionID: String) -> String? {
        let question = sentQuestions[questionID]
        switch answer.kind {
        case .yesNo(let yes):
            guard let question else { return yes ? "Yes" : "No" }
            let labels = OwnerQuestionFormatting.yesNoLabels(for: question)
            return yes ? labels.yes : labels.no
        case .choice(let choice):
            return choice
        case .perItem(let perItem):
            let findingNames = Dictionary(
                (question?.choiceItems ?? []).map { ($0.id, $0.label) },
                uniquingKeysWith: { first, _ in first }
            )
            return perItem.choices.sorted { $0.key < $1.key }
                .map { "\(findingNames[$0.key] ?? $0.key): \($0.value)" }
                .joined(separator: ", ")
        case .promptText(let value):
            return value
        case nil:
            return nil
        }
    }

    private func confirmationEffect(for question: Boss_Client_V1_OwnerQuestion, label: String) -> String? {
        let match = question.answerChoices.first { $0.label == label }
        guard let match, match.needsConfirmation, !match.confirmationEffect.isEmpty else { return nil }
        return match.confirmationEffect
    }

    private func bulkConfirmationEffect(for question: Boss_Client_V1_OwnerQuestion, labels: [String]) -> String? {
        for label in Set(labels) {
            if let effect = confirmationEffect(for: question, label: label) {
                return effect
            }
        }
        return nil
    }
}
