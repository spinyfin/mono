import BossChatImage
import Foundation
import PhotosUI
import SwiftUI

/// The message field, its photo picker and the images waiting to be sent.
struct ChatComposerView: View {
    @Environment(\.displayScale) private var displayScale
    @Bindable var chat: CoordinatorChatViewModel
    @State private var picked: [PhotosPickerItem] = []
    #if os(iOS)
    @State private var editor = ChatComposerInput.Editor()
    #endif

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

                messageField

                Button(action: send) {
                    Image(systemName: "arrow.up.circle.fill")
                        .font(.title)
                }
                .disabled(!chat.canSend)
                .accessibilityLabel("Send")
            }
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        #if targetEnvironment(simulator)
        .onAppear {
            if ProcessInfo.processInfo.arguments.contains("--capture-composer-probe") {
                ChatKeyboardSendProbe.sendFromComposer = send
            }
        }
        #endif
        .onChange(of: picked) { _, items in
            guard !items.isEmpty else { return }
            picked = []
            Task {
                await chat.addAttachments(
                    items.map { item in { try? await item.loadTransferable(type: Data.self) } })
            }
        }
    }

    private func send() {
        chat.send()
        #if os(iOS)
        // Clear before another keyboard edit can arrive, not after delivery.
        editor.synchronize(chat.draft)
        #endif
    }

    @ViewBuilder
    private var messageField: some View {
        #if os(iOS)
        ChatComposerInput(text: $chat.draft, editor: editor)
            .overlay(alignment: .topLeading) {
                if chat.draft.isEmpty {
                    Text("Message")
                        .foregroundStyle(.tertiary)
                        .padding(.horizontal, 7)
                        .padding(.vertical, 5)
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
            .background(.background, in: .rect(cornerRadius: 5))
            .overlay {
                RoundedRectangle(cornerRadius: 5)
                    .strokeBorder(.quaternary, lineWidth: 1 / displayScale)
                    .allowsHitTesting(false)
            }
        #else
        TextField("Message", text: $chat.draft, axis: .vertical)
            .lineLimit(1...6)
            .textFieldStyle(.roundedBorder)
        #endif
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
