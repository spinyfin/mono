import SwiftUI

enum StoredSecretPresence {
    static func statusLabel(stored: Bool) -> String {
        stored ? "Stored" : "Not set"
    }

    static func statusSymbol(stored: Bool) -> String {
        stored ? "checkmark.circle.fill" : "circle"
    }

    static func statusColor(stored: Bool) -> Color {
        stored ? .green : .secondary
    }
}

struct StoredSecretSettingsSection: View {
    let title: String
    let accountLabel: String
    let fieldPrompt: String
    let caption: String
    let clearButtonTitle: String
    let savedStatus: String
    let clearedStatus: String
    let readSecret: () -> String?
    let saveSecret: (String) throws -> Void
    let clearSecret: () throws -> Void
    /// Told whether a secret is stored: on appear and after each save or clear.
    let onStoredChange: (Bool) -> Void

    @State private var draft: String = ""
    @State private var hasStoredSecret: Bool
    @State private var errorMessage: String?
    @State private var statusMessage: String?

    init(
        title: String,
        accountLabel: String,
        fieldPrompt: String,
        caption: String,
        clearButtonTitle: String,
        savedStatus: String,
        clearedStatus: String,
        readSecret: @escaping () -> String?,
        saveSecret: @escaping (String) throws -> Void,
        clearSecret: @escaping () throws -> Void,
        onStoredChange: @escaping (Bool) -> Void = { _ in }
    ) {
        self.title = title
        self.accountLabel = accountLabel
        self.fieldPrompt = fieldPrompt
        self.caption = caption
        self.clearButtonTitle = clearButtonTitle
        self.savedStatus = savedStatus
        self.clearedStatus = clearedStatus
        self.readSecret = readSecret
        self.saveSecret = saveSecret
        self.clearSecret = clearSecret
        self.onStoredChange = onStoredChange
        _hasStoredSecret = State(initialValue: readSecret() != nil)
    }

    var body: some View {
        Section {
            HStack(spacing: 6) {
                Image(systemName: StoredSecretPresence.statusSymbol(stored: hasStoredSecret))
                    .foregroundStyle(StoredSecretPresence.statusColor(stored: hasStoredSecret))
                Text(accountLabel)
                    .font(.body.weight(.medium))
                Spacer()
                Text(StoredSecretPresence.statusLabel(stored: hasStoredSecret))
                    .foregroundStyle(.secondary)
            }
            .onAppear {
                hasStoredSecret = readSecret() != nil
                onStoredChange(hasStoredSecret)
            }

            VStack(alignment: .leading, spacing: 8) {
                SecureField(fieldPrompt, text: $draft)
                    .textFieldStyle(.roundedBorder)
                HStack(spacing: 8) {
                    Button("Save") {
                        save()
                    }
                    .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    if hasStoredSecret {
                        Button(clearButtonTitle) {
                            clear()
                        }
                    }
                }
                Text(caption)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if let errorMessage {
                    Text(errorMessage)
                        .font(.caption)
                        .foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                } else if let statusMessage {
                    Text(statusMessage)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.top, 4)
        } header: {
            Text(title)
        }
    }

    private func save() {
        let trimmed = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            errorMessage = "\(fieldPrompt) cannot be empty."
            statusMessage = nil
            return
        }
        do {
            try saveSecret(trimmed)
            draft = ""
            hasStoredSecret = true
            onStoredChange(true)
            errorMessage = nil
            statusMessage = savedStatus
        } catch {
            errorMessage = (error as? LocalizedError)?.errorDescription
                ?? error.localizedDescription
            statusMessage = nil
        }
    }

    private func clear() {
        do {
            try clearSecret()
            hasStoredSecret = false
            onStoredChange(false)
            errorMessage = nil
            statusMessage = clearedStatus
        } catch {
            errorMessage = (error as? LocalizedError)?.errorDescription
                ?? error.localizedDescription
            statusMessage = nil
        }
    }
}