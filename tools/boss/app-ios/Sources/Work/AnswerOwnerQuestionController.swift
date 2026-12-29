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
        case alreadyAnswered
        case noLongerOpen
    }

    struct PendingConfirmation: Equatable, Sendable {
        let id: UUID
        let questionID: String
        let title: String
        let message: String
        let answer: Boss_Client_V1_OwnerQuestionAnswer
    }

    let rootID: String
    private let board: WorkBoardViewModel
    private(set) var hasCapability = false
    private(set) var phases: [String: Phase] = [:]
    private(set) var perItemSelections: [String: [String: String]] = [:]
    private(set) var pendingConfirmation: PendingConfirmation?
    private var inFlight: Set<String> = []
    private var lastSubmitted: [String: Boss_Client_V1_OwnerQuestionAnswer] = [:]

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

    func submitFindings(_ question: Boss_Client_V1_OwnerQuestion) {
        guard canSubmitFindings(question) else { return }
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

    func confirm(_ pending: PendingConfirmation) async {
        guard pendingConfirmation?.id == pending.id else { return }
        pendingConfirmation = nil
        await send(questionID: pending.questionID, answer: pending.answer)
    }

    func cancelConfirmation() {
        pendingConfirmation = nil
    }

    func retry(_ question: Boss_Client_V1_OwnerQuestion) {
        guard let answer = lastSubmitted[question.questionID] else { return }
        Task { await send(questionID: question.questionID, answer: answer) }
    }

    /// When the live stream drops a question after a lost reply, treat it as settled.
    func observeLiveQuestions(_ liveIDs: Set<String>, streamCaughtUp: Bool) {
        guard streamCaughtUp else { return }
        for (questionID, phase) in phases {
            guard phase == .connectionLost || phase == .sending else { continue }
            if !liveIDs.contains(questionID) {
                phases[questionID] = .sent
            }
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
                phases[questionID] = .alreadyAnswered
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
