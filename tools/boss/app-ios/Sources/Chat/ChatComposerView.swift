import Foundation
import PhotosUI
import SwiftUI

/// The message field, its photo picker and the images waiting to be sent.
struct ChatComposerView: View {
    @Bindable var chat: CoordinatorChatViewModel
    @State private var picked: [PhotosPickerItem] = []

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let error = chat.composerError {
                Text(error)
                    .font(.caption)
                    .foregroundStyle(.red)
            }
            if !chat.attachments.isEmpty {
                chips
            }
            HStack(alignment: .bottom, spacing: 8) {
                PhotosPicker(
                    selection: $picked,
                    maxSelectionCount: ChatImageLimits.maxCount,
                    matching: .images
                ) {
                    Image(systemName: "photo.on.rectangle")
                        .font(.title3)
                        .frame(minWidth: 32, minHeight: 32)
                }
                .accessibilityLabel("Attach photos")

                TextField("Message", text: $chat.draft, axis: .vertical)
                    .lineLimit(1...6)
                    .textFieldStyle(.roundedBorder)

                Button {
                    chat.send()
                } label: {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.title)
                }
                .disabled(!chat.canSend)
                .accessibilityLabel("Send")
            }
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .onChange(of: picked) { _, items in
            guard !items.isEmpty else { return }
            picked = []
            Task {
                for item in items {
                    if let data = try? await item.loadTransferable(type: Data.self) {
                        await chat.addAttachment(data)
                    } else {
                        chat.reportUnreadablePhoto()
                    }
                }
            }
        }
    }

    private var chips: some View {
        let problems = chat.attachmentProblems
        return ScrollView(.horizontal) {
            HStack(alignment: .top, spacing: 10) {
                ForEach(chat.attachments) { attachment in
                    VStack(spacing: 2) {
                        DecodedImage(data: attachment.data, maxPixelSize: 192)
                            .frame(width: 64, height: 64)
                            .clipShape(.rect(cornerRadius: 8))
                            .overlay(alignment: .topTrailing) {
                                Button {
                                    chat.removeAttachment(attachment.id)
                                } label: {
                                    Image(systemName: "xmark.circle.fill")
                                        .symbolRenderingMode(.palette)
                                        .foregroundStyle(.white, .black.opacity(0.6))
                                }
                                .accessibilityLabel("Remove image")
                            }
                            .overlay {
                                if problems[attachment.id] != nil {
                                    RoundedRectangle(cornerRadius: 8).strokeBorder(.red, lineWidth: 2)
                                }
                            }
                        if let problem = problems[attachment.id] {
                            Text(problem)
                                .font(.caption2)
                                .foregroundStyle(.red)
                                .multilineTextAlignment(.center)
                                .frame(width: 96)
                        }
                    }
                }
            }
        }
    }
}
