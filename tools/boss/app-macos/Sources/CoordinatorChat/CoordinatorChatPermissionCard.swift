import SwiftUI

// MARK: - Presentation

/// What a permission card shows, derived from the request, this app's pending
/// answer and whether an answer could be delivered right now. Kept separate from
/// the view so each outcome can be tested without rendering.
struct CoordinatorChatPermissionPresentation: Equatable, Sendable {
    enum Phase: Equatable, Sendable {
        /// No answer yet; the agent's options are offered.
        case awaitingAnswer
        /// An answer is on its way to the engine.
        case sending(optionId: String)
        /// The agent got an answer.
        case selected(optionId: String, optionName: String?)
        /// Withdrawn by the agent (`withdrawn`) or cancelled with its turn.
        case cancelled(withdrawn: Bool)
        /// Resolved in a way this build does not recognise.
        case resolved
    }

    let title: String
    let kindLabel: String
    let phase: Phase
    let input: CoordinatorChatBoundedText?
    let options: [CoordinatorChatPermissionOption]
    /// Inline message for an answer that did not reach the engine.
    let errorMessage: String?
    /// The option buttons accept a tap.
    let optionsEnabled: Bool

    init(
        _ request: CoordinatorChatPermissionRequestItem,
        answer: CoordinatorChatPermissionAnswerState? = nil,
        canAnswer: Bool = true
    ) {
        title = request.title
        kindLabel = request.toolKind.displayLabel
        options = request.options
        input = request.input.flatMap { $0.isEmpty ? nil : CoordinatorChatBoundedText($0) }

        switch request.resolution {
        case .pending:
            switch answer {
            case let .sending(optionId):
                phase = .sending(optionId: optionId)
                errorMessage = nil
                optionsEnabled = false
            case let .failed(_, reason):
                phase = .awaitingAnswer
                errorMessage = reason
                optionsEnabled = canAnswer
            case nil:
                phase = .awaitingAnswer
                errorMessage = nil
                optionsEnabled = canAnswer
            }
        case let .selected(optionId, optionName):
            phase = .selected(optionId: optionId, optionName: optionName)
            errorMessage = nil
            optionsEnabled = false
        case let .cancelled(withdrawn):
            phase = .cancelled(withdrawn: withdrawn)
            errorMessage = nil
            optionsEnabled = false
        case .unknown:
            phase = .resolved
            errorMessage = nil
            optionsEnabled = false
        }
    }

    var isPending: Bool {
        switch phase {
        case .awaitingAnswer, .sending: true
        case .selected, .cancelled, .resolved: false
        }
    }

    /// One-line outcome for a resolved card; nil while pending.
    var outcomeLabel: String? {
        switch phase {
        case .awaitingAnswer, .sending:
            nil
        case let .selected(optionId, optionName):
            "Answered: \(optionName ?? optionId)"
        case let .cancelled(withdrawn):
            withdrawn ? "Withdrawn by the agent" : "Cancelled with the turn"
        case .resolved:
            "Resolved"
        }
    }

    var statusLabel: String {
        switch phase {
        case .awaitingAnswer: "needs your answer"
        case .sending: "sending…"
        case .selected: "answered"
        case let .cancelled(withdrawn): withdrawn ? "withdrawn" : "cancelled"
        case .resolved: "resolved"
        }
    }

    var tone: CoordinatorChatToolTone {
        switch phase {
        case .awaitingAnswer, .sending: .notRun
        case let .selected(optionId, _):
            options.first { $0.optionId == optionId }.map { Self.isReject($0.optionKind) } == true
                ? .neutral : .success
        case .cancelled, .resolved: .neutral
        }
    }

    /// The option the card marks as chosen: this app's pending answer or the
    /// resolved selection.
    var chosenOptionId: String? {
        switch phase {
        case let .sending(optionId), let .selected(optionId, _): optionId
        case .awaitingAnswer, .cancelled, .resolved: nil
        }
    }

    static func isReject(_ kind: CoordinatorChatPermissionOptionKind) -> Bool {
        switch kind {
        case .rejectOnce, .rejectAlways: true
        case .allowOnce, .allowAlways, .other: false
        }
    }
}

// MARK: - Card

/// A permission request from the agent. While pending it offers the agent's own
/// options as buttons; once resolved it shows what happened and the options are
/// no longer actionable.
struct CoordinatorChatPermissionCard: View {
    let request: CoordinatorChatPermissionRequestItem
    let answer: CoordinatorChatPermissionAnswerState?
    let canAnswer: Bool
    let onAnswer: (_ optionId: String) -> Void

    private var presentation: CoordinatorChatPermissionPresentation {
        CoordinatorChatPermissionPresentation(request, answer: answer, canAnswer: canAnswer)
    }

    var body: some View {
        let model = presentation
        VStack(alignment: .leading, spacing: 8) {
            header(model)
            if let input = model.input {
                CoordinatorChatBoundedBlock(text: input, rendersMarkdown: false)
            }
            if model.isPending {
                optionButtons(model)
            } else if let outcome = model.outcomeLabel {
                Label(outcome, systemImage: Self.outcomeIcon(model))
                    .font(.caption.weight(.medium))
                    .foregroundStyle(model.tone == .success ? Color.green : Color.secondary)
                    .accessibilityIdentifier("coordinator-chat-permission-outcome")
            }
            if let message = model.errorMessage {
                Label(message, systemImage: "exclamationmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("coordinator-chat-permission-error")
            }
            if model.isPending, !canAnswer, answer == nil {
                Text("Reconnect to the engine to answer.")
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(model.tone.color.opacity(model.isPending ? 0.10 : 0.06))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .stroke(model.tone.color.opacity(model.isPending ? 0.40 : 0.22), lineWidth: 1)
        )
        .textSelection(.enabled)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("coordinator-chat-permission-card")
    }

    private func header(_ model: CoordinatorChatPermissionPresentation) -> some View {
        HStack(spacing: 6) {
            Image(systemName: "hand.raised.fill")
                .font(.caption)
                .foregroundStyle(model.tone.color)
            Text("Permission: \(model.title)")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.primary)
                .lineLimit(2)
                .truncationMode(.tail)
            Spacer(minLength: 6)
            if case .sending = model.phase {
                ProgressView()
                    .controlSize(.mini)
                    .scaleEffect(0.7)
                    .frame(width: 14, height: 14)
            }
            Text(model.statusLabel)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }

    private func optionButtons(_ model: CoordinatorChatPermissionPresentation) -> some View {
        HStack(spacing: 6) {
            ForEach(model.options) { option in
                optionButton(option, model: model)
            }
            Spacer(minLength: 0)
        }
    }

    @ViewBuilder
    private func optionButton(
        _ option: CoordinatorChatPermissionOption,
        model: CoordinatorChatPermissionPresentation
    ) -> some View {
        let isChosen = model.chosenOptionId == option.optionId
        let button = Button {
            onAnswer(option.optionId)
        } label: {
            Text(option.name)
                .lineLimit(1)
        }
        .controlSize(.small)
        .disabled(!model.optionsEnabled)
        .accessibilityIdentifier("coordinator-chat-permission-option-\(option.optionId)")
        if option.optionKind == .allowOnce || option.optionKind == .allowAlways || isChosen {
            button.buttonStyle(.borderedProminent)
        } else {
            button.buttonStyle(.bordered)
        }
    }

    private static func outcomeIcon(_ model: CoordinatorChatPermissionPresentation) -> String {
        switch model.phase {
        case .selected: model.tone == .success ? "checkmark.circle.fill" : "xmark.circle.fill"
        case .cancelled: "slash.circle"
        case .awaitingAnswer, .sending, .resolved: "circle"
        }
    }
}
