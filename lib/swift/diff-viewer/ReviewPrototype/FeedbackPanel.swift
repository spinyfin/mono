import SwiftUI

struct FeedbackPanel: View {
    @ObservedObject var state: ReviewState

    var body: some View {
        VStack(alignment: .leading, spacing: 9) {
            HStack {
                Label("Conversation", systemImage: "bubble.left.and.bubble.right")
                    .font(.system(size: 12, weight: .semibold))
                Text("CANNED DEMO").font(.system(size: 9, weight: .bold)).foregroundStyle(.secondary)
                Spacer()
                Button { state.feedbackAnchor = nil } label: { Image(systemName: "xmark") }.buttonStyle(.plain)
            }
            ReviewMarkdown(source: state.feedbackAnchor ?? "PR chat", size: 10, leading: 2)
                .foregroundStyle(.secondary).lineLimit(2).textSelection(.enabled)
            if !state.currentThreads.isEmpty {
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        ForEach(state.currentThreads) { thread in
                            VStack(alignment: .leading, spacing: 6) {
                                ReviewMarkdown(source: thread.text, size: 12, weight: .medium, leading: 3)
                                ReviewMarkdown(source: thread.anchor, size: 9, leading: 2).foregroundStyle(.secondary).lineLimit(2)
                                Label(thread.revision ? "Revision queued · simulated" : "Example answer · canned",
                                      systemImage: thread.revision ? "arrow.triangle.branch" : "sparkle")
                                    .font(.system(size: 10, weight: .semibold)).foregroundStyle(ReviewStyle.accent)
                                ReviewMarkdown(source: thread.response, size: 12, leading: 3)
                            }.padding(10).frame(maxWidth: .infinity, alignment: .leading)
                                .background(ReviewStyle.accent.opacity(0.07), in: RoundedRectangle(cornerRadius: 8))
                        }
                    }
                }.frame(minHeight: 88, maxHeight: 150)
            }
            VStack(alignment: .leading, spacing: 9) {
                HStack {
                    Picker("Intent", selection: $state.requestChange) {
                        Text("Ask a question").tag(false)
                        Text("Request a change").tag(true)
                    }.pickerStyle(.segmented)
                    Button("Try example") {
                        state.draft = state.requestChange ? state.exampleRequest : state.exampleQuestion
                    }.font(.system(size: 11))
                }
                HStack(alignment: .bottom) {
                    TextField(state.requestChange ? "Describe the change…" : "Ask about this change…", text: $state.draft, axis: .vertical)
                        .lineLimit(1...3).textFieldStyle(.roundedBorder).font(.system(size: 12))
                    Button(state.requestChange ? "Queue revision" : "Ask") { state.submit() }
                        .buttonStyle(.borderedProminent)
                        .disabled(state.draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                Text("Replies are prewritten examples; they do not interpret your message.")
                    .font(.system(size: 9)).foregroundStyle(.secondary)
            }
            .background(ChromeReporter(state: state, name: "composer"))
            .layoutPriority(1)
        }.padding(14).background(ReviewStyle.paper)
            .frame(maxHeight: state.currentThreads.isEmpty ? nil : .infinity)
    }
}
