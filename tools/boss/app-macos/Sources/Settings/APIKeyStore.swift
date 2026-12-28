import Foundation
import Security

/// Which stored secret an [[APIKeyStore]] operation is about. The raw value is
/// the keychain account name. Every per-account choice (override variable,
/// file, human-facing name) is an exhaustive `switch` over this enum, so a new
/// account cannot fall through to another account's file.
enum APIKeyStoreAccount: String, CaseIterable {
    case anthropicApiKey = "ANTHROPIC_API_KEY"
    /// Kept as the historical `BOSS_BEDROCK_BEARER_TOKEN` identifier so the
    /// app and the engine's per-worker reader agree on one account.
    case bedrockBearerToken = "BOSS_BEDROCK_BEARER_TOKEN"
    case openRouterApiKey = "BOSS_OPENROUTER_API_KEY"
}

/// Storage for user-supplied secrets: the Anthropic API key the app injects
/// into the engine subprocess environment, and the Amazon Bedrock bearer
/// token and OpenRouter API key the engine reads for itself at each Bedrock or
/// OpenRouter worker launch.
///
/// Persists each secret so it is not readable from a plain `defaults read`
/// dump and benefits from OS-level protections. Before this store existed
/// the only way to feed a key to the engine was a shell `export`, which
/// doesn't survive launching Boss from Finder/Spotlight.
///
/// The accounts deliberately have different delivery contracts:
///
///   - `ANTHROPIC_API_KEY` is still injected into the engine environment by
///     `EngineProcessController`, overriding any inherited value; saving or
///     clearing it restarts the engine so the new value takes effect.
///   - The Bedrock bearer token is never passed through the engine
///     environment and saving or clearing it never restarts the engine. The
///     engine reads this store directly when it launches a Bedrock worker,
///     so the change applies to the next worker. The on-disk contract for
///     that reader is documented in
///     `tools/boss/docs/driver-traffic-and-api-key-settings.md`.
///   - The OpenRouter API key follows the Bedrock contract: the engine reads
///     this store when it launches an OpenRouter worker, and the key is never
///     part of the engine environment.
///
/// ## Storage backend (issue #784)
///
/// The backend is chosen at runtime, because the legacy *file-based*
/// keychain authorizes reads via an interactive ACL bound to the calling
/// app's code signature: ad-hoc dev builds re-sign with a fresh cdhash on
/// every rebuild, so "Always Allow" never sticks and macOS re-prompts on
/// each launch and Settings open.
///
///   - **A build that holds the `keychain-access-groups` entitlement**
///     uses the *data-protection* keychain (`kSecUseDataProtectionKeychain`).
///     Those items are gated by access-group membership rather than an ACL,
///     so no password dialog is ever raised regardless of signature. No
///     build ships that entitlement today: macOS honours it only together
///     with an embedded provisioning profile, which the Developer ID signed
///     release does not carry (`installer/entitlements/app.entitlements`
///     and `tools/boss/docs/boss-app-signing.md` say why).
///   - **Builds without a provisioning profile** (the ad-hoc bazel
///     `macos_application` and the release signed from it) MUST NOT carry
///     that entitlement:
///     `keychain-access-groups` is an Apple *restricted* entitlement and
///     AMFI SIGKILLs an ad-hoc binary that declares it at exec (#784 — the
///     reason c4e15f51 had to be reverted in #786). Without the
///     entitlement, `SecItemAdd` / `SecItemUpdate` return
///     `errSecMissingEntitlement` (-34018), so we fall back to a `0600`
///     file under Application Support. A file's identity is stable across
///     rebuilds, so unlike the legacy keychain it never re-prompts when
///     the ad-hoc cdhash changes — and it never raises a dialog at all.
///
/// Selection cannot be a compile-time flag: release builds are the *same*
/// bazel binary re-signed by `installer/sign-boss-app.sh`, so the running
/// process checks the `keychain-access-groups` entitlement at runtime via
/// `SecTaskCopyValueForEntitlement` to discover whether it is entitled.
/// Note: a `SecItemCopyMatching` read-probe is NOT used here because it
/// returns `errSecItemNotFound` on both entitled *and* unentitled processes
/// when no item exists yet — it cannot distinguish dev from release builds.
///
/// A key previously stored under the legacy keychain is not visible to
/// either backend; the user re-enters it once in Settings (no
/// auto-migration, since a legacy read would itself raise the dialog we
/// are removing).
enum APIKeyStore {
    /// Service identifier for every keychain item this app owns.
    /// Distinct from `CFBundleIdentifier` so a future "second secret"
    /// can reuse the same generic-password class without colliding on
    /// the (service, account) primary key.
    static let service = "dev.spinyfin.bossmacapp.secrets"

    /// Account for the `ANTHROPIC_API_KEY` entry. Its name matches the env
    /// var the engine reads so the indirection has only one canonical
    /// name to keep in sync.
    static let anthropicApiKeyAccount = APIKeyStoreAccount.anthropicApiKey

    /// Account for the Bedrock bearer token.
    static let bedrockBearerTokenAccount = APIKeyStoreAccount.bedrockBearerToken

    /// Account for the OpenRouter API key.
    static let openRouterApiKeyAccount = APIKeyStoreAccount.openRouterApiKey

    /// Stable on-disk location of the Bedrock token, relative to the user's
    /// home directory. This is part of the engine-readable store contract:
    /// the engine mirrors this path when it reads the token at Bedrock
    /// worker launch. See
    /// `tools/boss/docs/driver-traffic-and-api-key-settings.md`.
    static let bedrockBearerTokenFileRelativePath =
        "Library/Application Support/Boss/bedrock-bearer-token"

    /// Stable on-disk location of the OpenRouter key, relative to the user's
    /// home directory. The engine mirrors this path when it launches an
    /// OpenRouter worker.
    static let openRouterApiKeyFileRelativePath =
        "Library/Application Support/Boss/openrouter-api-key"

    /// Env var that forces the Anthropic file backend at an explicit path.
    /// Set by tests so they never read or clobber the real user's stored key
    /// (the #705 production-path hazard) and never depend on the test
    /// host's code signature. Also serves as a power-user escape hatch.
    static let fileOverrideEnvVar = "BOSS_API_KEY_FILE"

    /// Env var that forces the Bedrock file backend at an explicit path.
    /// Same isolation contract as `fileOverrideEnvVar`.
    static let bedrockFileOverrideEnvVar = "BOSS_BEDROCK_TOKEN_FILE"

    /// Env var that forces the OpenRouter file backend at an explicit path.
    /// Same isolation contract as `fileOverrideEnvVar`; the engine honours
    /// the same variable.
    static let openRouterFileOverrideEnvVar = "BOSS_OPENROUTER_KEY_FILE"

    // MARK: - Public API

    /// Read the stored API key, or `nil` if no entry exists.
    ///
    /// Returns `nil` on any error too — a corrupted entry must not block
    /// engine launch. The user can still set the key from their shell or
    /// paste it again in Settings to overwrite the bad entry.
    static func readAnthropicApiKey() -> String? {
        read(account: anthropicApiKeyAccount)
    }

    /// Persist a non-empty API key, replacing any existing entry.
    /// Empty / whitespace-only values are rejected so a "save" never
    /// silently clobbers a real key with an unusable empty string —
    /// callers wanting "clear" must call `clearAnthropicApiKey()`.
    static func saveAnthropicApiKey(_ value: String) throws {
        try save(value, account: anthropicApiKeyAccount)
    }

    /// Remove any stored API key. Idempotent — succeeds even if no
    /// entry exists, so callers can wire a "Clear" button without
    /// worrying about double-click races.
    static func clearAnthropicApiKey() throws {
        try clear(account: anthropicApiKeyAccount)
    }

    /// Read the stored Bedrock bearer token, or `nil` if no entry exists.
    /// Same error-to-nil contract as `readAnthropicApiKey()`.
    static func readBedrockBearerToken() -> String? {
        read(account: bedrockBearerTokenAccount)
    }

    /// Persist a non-empty Bedrock bearer token, replacing any existing
    /// entry. Empty values are rejected; callers wanting "clear" must
    /// call `clearBedrockBearerToken()`.
    static func saveBedrockBearerToken(_ value: String) throws {
        try save(value, account: bedrockBearerTokenAccount)
    }

    /// Remove any stored Bedrock bearer token. Idempotent.
    static func clearBedrockBearerToken() throws {
        try clear(account: bedrockBearerTokenAccount)
    }

    /// Read the stored OpenRouter API key, or `nil` if no entry exists.
    /// Same error-to-nil contract as `readAnthropicApiKey()`.
    static func readOpenRouterApiKey() -> String? {
        read(account: openRouterApiKeyAccount)
    }

    /// Persist a non-empty OpenRouter API key, replacing any existing entry.
    /// Empty values are rejected; callers wanting "clear" must call
    /// `clearOpenRouterApiKey()`.
    static func saveOpenRouterApiKey(_ value: String) throws {
        try save(value, account: openRouterApiKeyAccount)
    }

    /// Remove any stored OpenRouter API key. Idempotent.
    static func clearOpenRouterApiKey() throws {
        try clear(account: openRouterApiKeyAccount)
    }

    private static func read(account: APIKeyStoreAccount) -> String? {
        switch backend(for: account) {
        case .keychain:
            return keychainRead(account: account)
        case .file(let path):
            return fileRead(path)
        }
    }

    private static func save(_ value: String, account: APIKeyStoreAccount) throws {
        let trimmed = value.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw APIKeyStoreError.empty(account: account)
        }
        guard let data = trimmed.data(using: .utf8) else {
            throw APIKeyStoreError.encodingFailed(account: account)
        }
        switch backend(for: account) {
        case .keychain:
            try keychainSave(data, account: account)
        case .file(let path):
            try fileSave(data, at: path, account: account)
        }
    }

    private static func clear(account: APIKeyStoreAccount) throws {
        switch backend(for: account) {
        case .keychain:
            try keychainClear(account: account)
        case .file(let path):
            try fileClear(path, account: account)
        }
    }

    // MARK: - Backend selection

    private enum Backend {
        case keychain
        case file(path: String)
    }

    /// Resolve the active backend for this account. Recomputed on each
    /// call (the keychain probe is a single cheap query and these
    /// operations are infrequent) so a test can point the per-account
    /// file-override env var at a temp path per-test without process-wide
    /// caching getting in the way.
    private static func backend(for account: APIKeyStoreAccount) -> Backend {
        let overrideEnv = fileOverrideEnvVar(for: account)
        if let override = ProcessInfo.processInfo.environment[overrideEnv],
           !override.isEmpty {
            return .file(path: override)
        }
        return dataProtectionKeychainAvailable()
            ? .keychain
            : .file(path: defaultFilePath(for: account))
    }

    private static func fileOverrideEnvVar(for account: APIKeyStoreAccount) -> String {
        switch account {
        case .anthropicApiKey: return fileOverrideEnvVar
        case .bedrockBearerToken: return bedrockFileOverrideEnvVar
        case .openRouterApiKey: return openRouterFileOverrideEnvVar
        }
    }

    /// `true` when the data-protection keychain is usable by this
    /// process. Detected by checking whether the `keychain-access-groups`
    /// entitlement is present in the running process.
    ///
    /// A `SecItemCopyMatching` read-probe was used previously, but it
    /// is unreliable: `SecItemCopyMatching` returns `errSecItemNotFound`
    /// on both entitled *and* unentitled processes when no item exists,
    /// so the probe cannot distinguish a Developer ID release build from
    /// an ad-hoc dev build. `SecItemAdd` / `SecItemUpdate` do enforce the
    /// entitlement and fail with `errSecMissingEntitlement` (-34018) on
    /// ad-hoc builds — which is exactly the production bug this probe is
    /// meant to prevent. Checking the entitlement directly is accurate
    /// and involves no keychain I/O.
    private static func dataProtectionKeychainAvailable() -> Bool {
        guard let task = SecTaskCreateFromSelf(nil) else { return false }
        let value = SecTaskCopyValueForEntitlement(
            task, "keychain-access-groups" as CFString, nil)
        return value != nil
    }

    /// Default file-backend location: a `0600` file in the shared
    /// `Boss` Application Support directory (the same dir the engine
    /// control token lives in — see `BossEnginePaths`). Each account
    /// owns its own filename so two secrets never share a file.
    ///
    /// The Bedrock and OpenRouter filenames are stable engine-readable
    /// contracts (`bedrockBearerTokenFileRelativePath`,
    /// `openRouterApiKeyFileRelativePath`).
    private static func defaultFilePath(for account: APIKeyStoreAccount) -> String {
        let home = ProcessInfo.processInfo.environment["HOME"] ?? NSHomeDirectory()
        switch account {
        case .anthropicApiKey:
            return "\(home)/Library/Application Support/Boss/anthropic-api-key"
        case .bedrockBearerToken:
            return "\(home)/\(bedrockBearerTokenFileRelativePath)"
        case .openRouterApiKey:
            return "\(home)/\(openRouterApiKeyFileRelativePath)"
        }
    }

    // MARK: - Keychain backend (Developer ID release)

    private static func keychainRead(account: APIKeyStoreAccount) -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account.rawValue,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
            kSecUseDataProtectionKeychain as String: true,
        ]
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        guard status == errSecSuccess,
              let data = item as? Data,
              let value = String(data: data, encoding: .utf8),
              !value.isEmpty
        else {
            return nil
        }
        return value
    }

    private static func keychainSave(_ data: Data, account: APIKeyStoreAccount) throws {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account.rawValue,
            kSecUseDataProtectionKeychain as String: true,
        ]
        let attributesToUpdate: [String: Any] = [
            kSecValueData as String: data,
        ]

        let updateStatus = SecItemUpdate(query as CFDictionary, attributesToUpdate as CFDictionary)
        switch updateStatus {
        case errSecSuccess:
            return
        case errSecItemNotFound:
            var addQuery = query
            addQuery[kSecValueData as String] = data
            // Restrict access to "this device only, after first unlock"
            // so the key never roams via iCloud Keychain and is unavailable
            // when the device is locked at boot.
            addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            let addStatus = SecItemAdd(addQuery as CFDictionary, nil)
            guard addStatus == errSecSuccess else {
                throw APIKeyStoreError.keychainStatus(addStatus)
            }
        default:
            throw APIKeyStoreError.keychainStatus(updateStatus)
        }
    }

    private static func keychainClear(account: APIKeyStoreAccount) throws {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account.rawValue,
            kSecUseDataProtectionKeychain as String: true,
        ]
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw APIKeyStoreError.keychainStatus(status)
        }
    }

    // MARK: - File backend (ad-hoc dev)

    private static func fileRead(_ path: String) -> String? {
        guard let data = FileManager.default.contents(atPath: path),
              let value = String(data: data, encoding: .utf8)?
                  .trimmingCharacters(in: .whitespacesAndNewlines),
              !value.isEmpty
        else {
            return nil
        }
        return value
    }

    private static func fileSave(_ data: Data, at path: String, account: APIKeyStoreAccount) throws {
        let url = URL(fileURLWithPath: path)
        let fileManager = FileManager.default
        // Create the parent dir 0700 so even the brief atomic-write temp
        // file is unreadable by other local users. Existing dirs keep
        // their perms (createDirectory only applies attrs to new dirs),
        // which is fine — the engine already owns this dir 0700.
        do {
            try fileManager.createDirectory(
                at: url.deletingLastPathComponent(),
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            try data.write(to: url, options: [.atomic])
            // .atomic renames a temp file into place, so the final file
            // inherits umask perms — force 0600 explicitly.
            try fileManager.setAttributes([.posixPermissions: 0o600], ofItemAtPath: path)
        } catch {
            throw APIKeyStoreError.fileError(account: account, error)
        }
    }

    private static func fileClear(_ path: String, account: APIKeyStoreAccount) throws {
        let fileManager = FileManager.default
        guard fileManager.fileExists(atPath: path) else {
            return
        }
        do {
            try fileManager.removeItem(atPath: path)
        } catch {
            throw APIKeyStoreError.fileError(account: account, error)
        }
    }
}

enum APIKeyStoreError: Error, LocalizedError {
    case empty(account: APIKeyStoreAccount)
    case encodingFailed(account: APIKeyStoreAccount)
    case keychainStatus(OSStatus)
    case fileError(account: APIKeyStoreAccount, Error)

    var errorDescription: String? {
        switch self {
        case .empty(let account):
            return "\(Self.subject(for: account)) cannot be empty."
        case .encodingFailed(let account):
            return "Could not encode \(Self.subject(for: account)) as UTF-8."
        case .keychainStatus(let status):
            let message = SecCopyErrorMessageString(status, nil) as String?
            return "Keychain error \(status): \(message ?? "unknown")"
        case .fileError(let account, let error):
            return "Could not access \(Self.subject(for: account)) file: \(error.localizedDescription)"
        }
    }

    /// Human-facing name of the stored secret. Kept in one place so a
    /// Bedrock failure can never say "API key" (review finding C3).
    private static func subject(for account: APIKeyStoreAccount) -> String {
        switch account {
        case .anthropicApiKey: return "API key"
        case .bedrockBearerToken: return "Bedrock token"
        case .openRouterApiKey: return "OpenRouter API key"
        }
    }
}
