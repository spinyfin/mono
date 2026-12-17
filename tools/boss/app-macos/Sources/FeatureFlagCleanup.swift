import SwiftUI

struct FlagCleanupPreview: Equatable {
    let name: String
    let currentState: String
    let suggestedEnabled: Bool?
    let taskID: String?
    let productID: String

    static func parse(_ payload: [String: Any]) -> Self? {
        guard let name = payload["name"] as? String,
              let state = payload["current_state"] as? String,
              let product = payload["product_id"] as? String else { return nil }
        return Self(name: name, currentState: state,
                    suggestedEnabled: payload["suggested_enabled"] as? Bool,
                    taskID: payload["task_id"] as? String, productID: product)
    }

    var explanation: String {
        if taskID != nil {
            return "A cleanup task is already open for this flag. Open it instead of filing another."
        }
        if let suggestedEnabled {
            return "The flag will be removed and the code changed so the feature is permanently \(suggestedEnabled ? "ON" : "OFF")."
        }
        return "The feature does not have one effective state. Choose whether to keep it on or off. The flag will be removed and the code changed to make that choice permanent."
    }

    static func showsButton(name: String, developmentMode: Bool, experiments: [ExperimentListEntry]) -> Bool {
        developmentMode && experimentKey(forSplitFlag: name, experiments: experiments) == nil
    }

    static func experimentKey(forSplitFlag name: String, experiments: [ExperimentListEntry]) -> String? {
        experiments.first { $0.splits && name == "\($0.key)_ab_split" }?.key
    }
}

struct FlagCleanupButton: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    let name: String
    var appLocalEnabled: Bool?
    @State private var showingDialog = false

    var body: some View {
        if FlagCleanupPreview.showsButton(
            name: name, developmentMode: chatModel.isFlagCleanupEnabled,
            experiments: chatModel.featureFlagExperiments
        ) {
            Button(chatModel.flagCleanupResponses[name]?.taskID == nil ? "Clean up" : "Cleanup filed") {
                showingDialog = true
            }
            .controlSize(.small)
            .sheet(isPresented: $showingDialog) {
                FlagCleanupDialog(name: name, appLocalEnabled: appLocalEnabled)
                    .environmentObject(chatModel)
            }
        }
    }
}

struct FlagCleanupDialog: View {
    @EnvironmentObject private var chatModel: ChatViewModel
    @Environment(\.dismiss) private var dismiss
    let name: String
    var appLocalEnabled: Bool?
    private let refreshOnAppear: Bool
    @State private var choice: Bool?
    /// What the dialog showed when the user filed. Held until the request
    /// settles, so the reply cannot re-render it as "already open" while it
    /// is being dismissed.
    @State private var submitted: FlagCleanupPreview?
    @State private var error: String?

    init(
        name: String,
        appLocalEnabled: Bool? = nil,
        refreshOnAppear: Bool = true,
        initialSubmission: FlagCleanupPreview? = nil,
        initialError: String? = nil
    ) {
        self.name = name
        self.appLocalEnabled = appLocalEnabled
        self.refreshOnAppear = refreshOnAppear
        _submitted = State(initialValue: initialSubmission)
        _error = State(initialValue: initialError)
    }

    private var preview: FlagCleanupPreview? { submitted ?? chatModel.flagCleanupResponses[name] }
    private var selectedValue: Bool? { preview?.suggestedEnabled ?? choice }
    private var filing: Bool { submitted != nil }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Clean up \(name)").font(.headline)
            if let preview {
                Text("Current state: \(preview.currentState)")
                Text(preview.explanation)
                if preview.taskID == nil && preview.suggestedEnabled == nil {
                    Picker("Permanent behavior", selection: $choice) {
                        Text("Choose…").tag(nil as Bool?)
                        Text("Keep it on").tag(true as Bool?)
                        Text("Keep it off").tag(false as Bool?)
                    }
                    if let choice {
                        Text(choice
                             ? "Keep the feature code and remove the OFF branch."
                             : "Delete the feature code path and keep the OFF behavior.")
                            .foregroundStyle(.secondary)
                    }
                }
            } else if error == nil {
                ProgressView("Checking current state and existing cleanup tasks…")
            }
            if let error { Text(error).foregroundStyle(.red).textSelection(.enabled) }
            HStack {
                Spacer()
                Button("Cancel") { dismiss() }.keyboardShortcut(.cancelAction)
                if let preview, let taskID = preview.taskID {
                    Button("Open cleanup task") {
                        _ = chatModel.revealWorkCard(taskID, productID: preview.productID)
                        dismiss()
                    }
                    .keyboardShortcut(.defaultAction)
                } else {
                    Button(filing ? "Filing…" : "File cleanup task") { file() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(selectedValue == nil || filing || !chatModel.isFlagCleanupEnabled)
                }
            }
        }
        .padding(24)
        .frame(width: 480)
        .onAppear {
            if refreshOnAppear && chatModel.requestFlagCleanup(name: name, appLocalEnabled: appLocalEnabled) == nil {
                error = "Could not reach the engine. Close this dialog and try again."
            }
        }
        .onChange(of: chatModel.flagCleanupFiledNotice) { _, notice in
            if filing && notice?.name == name { dismiss() }
        }
        .onChange(of: chatModel.flagCleanupErrors[name]) { _, message in
            if let message { error = message; submitted = nil }
        }
    }

    private func file() {
        guard let selectedValue else { return }
        submitted = preview
        error = nil
        if chatModel.requestFlagCleanup(name: name, keepEnabled: selectedValue, appLocalEnabled: appLocalEnabled) == nil {
            error = "Could not reach the engine. Try again."
            submitted = nil
        }
    }
}

/// Confirms a just-filed cleanup task in the Feature Flags pane, where the
/// dialog that filed it has already dismissed itself.
struct FlagCleanupFiledNoticeBar: View {
    @EnvironmentObject private var chatModel: ChatViewModel

    var body: some View {
        if let notice = chatModel.flagCleanupFiledNotice {
            HStack(spacing: 8) {
                Image(systemName: "checkmark.circle.fill")
                    .foregroundStyle(.green)
                Text("Filed a cleanup task for \(notice.name).")
                    .font(.callout)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 0)
                Button("Open cleanup task") { chatModel.openFiledFlagCleanupTask() }
                    .controlSize(.small)
                Button {
                    chatModel.flagCleanupFiledNotice = nil
                } label: {
                    Image(systemName: "xmark")
                }
                .buttonStyle(.borderless)
                .controlSize(.small)
                .help("Dismiss this notice")
                .accessibilityLabel("Dismiss notice")
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .background(Color.green.opacity(0.12))
            .accessibilityElement(children: .contain)
            .accessibilityIdentifier("flag-cleanup-filed-notice")
        }
    }
}
