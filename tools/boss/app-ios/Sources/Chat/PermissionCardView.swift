import BossClientProtocol
import SwiftUI

/// A tool permission prompt: answerable while it is pending and live.
struct PermissionCardView: View {
    let request: Boss_Client_V1_PermissionRequest
    let row: ChatRow
    let chat: CoordinatorChatViewModel

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Label(request.title.isEmpty ? "Permission needed" : request.title, systemImage: "hand.raised")
                .font(.subheadline.bold())
            if request.hasInput, !request.input.isEmpty {
                Text(request.input)
                    .font(.caption.monospaced())
                    .lineLimit(8)
                    .textSelection(.enabled)
            }
            outcome
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.orange.opacity(0.1), in: .rect(cornerRadius: 12))
        .overlay {
            RoundedRectangle(cornerRadius: 12).strokeBorder(.orange.opacity(0.4))
        }
    }

    @ViewBuilder private var outcome: some View {
        switch request.resolution {
        case .pending:
            if row.isLive {
                answers
            } else {
                note("Not answered")
            }
        case .selected:
            let chosen = request.options.first { $0.optionID == request.selectedOptionID }
            note("Answered: \(chosen?.name ?? request.selectedOptionID)")
        case .cancelled:
            note("Cancelled")
        case .unspecified, .UNRECOGNIZED:
            note("Update Boss iOS to see this request's state")
        }
    }

    @ViewBuilder private var answers: some View {
        switch chat.permissionAnswer(request.requestID, generationID: row.generationID) {
        case .answered:
            note("Answer sent")
        case .sending:
            ProgressView()
        case .failed(let message):
            Text(message)
                .font(.caption)
                .foregroundStyle(.red)
            options
        case nil:
            options
        }
    }

    private var options: some View {
        VStack(spacing: 6) {
            ForEach(request.options, id: \.optionID) { option in
                button(option)
            }
        }
    }

    @ViewBuilder private func button(_ option: Boss_Client_V1_PermissionOption) -> some View {
        let answer = Button {
            chat.answerPermission(request.requestID, optionID: option.optionID, generationID: row.generationID)
        } label: {
            Text(option.name)
                .frame(maxWidth: .infinity)
        }
        switch option.kind {
        case .allowOnce:
            answer.buttonStyle(.borderedProminent)
        case .rejectOnce, .rejectAlways:
            answer.buttonStyle(.bordered).tint(.red)
        case .allowAlways, .unspecified, .UNRECOGNIZED:
            answer.buttonStyle(.bordered)
        }
    }

    private func note(_ text: String) -> some View {
        Text(text)
            .font(.caption)
            .foregroundStyle(.secondary)
    }
}
