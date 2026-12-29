import SwiftUI

/// OpenRouter API-key controls in Settings → Engine.
///
/// Mirrors `AmazonBedrockSettingsSection`: the stored value is never shown
/// after save, the SecureField is a write-only draft, and the status line is
/// driven by the store's own presence bit. The engine reads the same store
/// when it launches each OpenRouter worker, so no engine restart is involved.
/// The section owns its state, so the Engine pane only has to place it.
struct OpenRouterSettingsSection: View {
    @State private var keyDraft: String = ""
    @State private var hasStoredKey: Bool = APIKeyStore.readOpenRouterApiKey() != nil
    @State private var errorMessage: String?
    @State private var statusMessage: String?

    var body: some View {
        Section {
            HStack(spacing: 6) {
                Image(systemName: BedrockTokenPresence.statusSymbol(stored: hasStoredKey))
                    .foregroundStyle(BedrockTokenPresence.statusColor(stored: hasStoredKey))
                Text(APIKeyStore.openRouterApiKeyAccount.rawValue)
                    .font(.body.weight(.medium))
                Spacer()
                Text(BedrockTokenPresence.statusLabel(stored: hasStoredKey))
                    .foregroundStyle(.secondary)
            }
            .onAppear {
                // Reflect edits made outside this pane since it was built.
                hasStoredKey = APIKeyStore.readOpenRouterApiKey() != nil
            }

            VStack(alignment: .leading, spacing: 8) {
                SecureField("OpenRouter API key", text: $keyDraft)
                    .textFieldStyle(.roundedBorder)
                HStack(spacing: 8) {
                    Button("Save") {
                        save()
                    }
                    .disabled(keyDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    if hasStoredKey {
                        Button("Clear stored key") {
                            clear()
                        }
                    }
                }
                Text("Used by the OpenRouter worker driver. The key is read from the secret store when each OpenRouter worker starts, so saving, replacing or clearing it needs no engine restart. The key is never shown again after save.")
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
            Text("OpenRouter")
        }
    }

    private func save() {
        do {
            try APIKeyStore.saveOpenRouterApiKey(keyDraft)
            keyDraft = ""
            hasStoredKey = true
            errorMessage = nil
            statusMessage = "Saved. The next OpenRouter worker will use it."
        } catch {
            errorMessage = error.localizedDescription
            statusMessage = nil
        }
    }

    private func clear() {
        do {
            try APIKeyStore.clearOpenRouterApiKey()
            hasStoredKey = false
            errorMessage = nil
            statusMessage = "Cleared. OpenRouter work will wait until a key is saved."
        } catch {
            errorMessage = error.localizedDescription
            statusMessage = nil
        }
    }
}
