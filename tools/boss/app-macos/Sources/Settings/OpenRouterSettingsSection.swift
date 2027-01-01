import SwiftUI

struct OpenRouterSettingsSection: View {
    @EnvironmentObject private var windowModel: WindowScopedModel

    private var chatModel: ChatViewModel { windowModel.model }

    var body: some View {
        StoredSecretSettingsSection(
            title: "OpenRouter",
            accountLabel: APIKeyStore.openRouterApiKeyAccount.rawValue,
            fieldPrompt: "OpenRouter API key",
            caption: "Used by the OpenRouter worker driver. The key is read from the secret store when each OpenRouter worker starts, so saving, replacing or clearing it needs no engine restart. The key is never shown again after save.",
            clearButtonTitle: "Clear stored key",
            savedStatus: "Saved. The next OpenRouter worker will use it.",
            clearedStatus: "Cleared. OpenRouter work will wait until a key is saved.",
            readSecret: APIKeyStore.readOpenRouterApiKey,
            saveSecret: APIKeyStore.saveOpenRouterApiKey,
            clearSecret: APIKeyStore.clearOpenRouterApiKey,
            onStoredChange: { chatModel.openRouterKeyStored = $0 }
        )
    }
}