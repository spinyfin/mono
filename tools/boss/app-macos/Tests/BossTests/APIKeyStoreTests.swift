import XCTest
@testable import Boss

/// Covers the file backend of [[APIKeyStore]] — the path ad-hoc dev
/// builds take when the data-protection keychain is unavailable (issue
/// #784). Setting `BOSS_API_KEY_FILE` forces the file backend at a temp
/// path, so the suite never probes the keychain, never depends on the
/// test host's code signature, and never reads or clobbers the real
/// user's stored key (the #705 production-path hazard).
final class APIKeyStoreTests: XCTestCase {
    private var keyPath: String!
    private var bedrockPath: String!
    private var openRouterPath: String!

    override func setUp() {
        super.setUp()
        // A path two levels deep that does NOT yet exist, so saving also
        // exercises intermediate-directory creation.
        let temporaryDirectory = ProcessInfo.processInfo.environment["TEST_TMPDIR"]
            ?? NSTemporaryDirectory()
        let dir = temporaryDirectory
            + "/"
            + "boss-apikeystore-tests-\(UUID().uuidString)/nested"
        keyPath = dir + "/anthropic-api-key"
        bedrockPath = dir + "/bedrock-bearer-token"
        openRouterPath = dir + "/openrouter-api-key"
        setenv(APIKeyStore.fileOverrideEnvVar, keyPath, 1)
        setenv(APIKeyStore.bedrockFileOverrideEnvVar, bedrockPath, 1)
        setenv(APIKeyStore.openRouterFileOverrideEnvVar, openRouterPath, 1)
    }

    override func tearDown() {
        unsetenv(APIKeyStore.fileOverrideEnvVar)
        unsetenv(APIKeyStore.bedrockFileOverrideEnvVar)
        unsetenv(APIKeyStore.openRouterFileOverrideEnvVar)
        if let keyPath {
            // Remove the whole temp tree, not just the file.
            let root = URL(fileURLWithPath: keyPath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
            try? FileManager.default.removeItem(at: root)
        }
        keyPath = nil
        bedrockPath = nil
        openRouterPath = nil
        super.tearDown()
    }

    func testReadReturnsNilWhenNoFileExists() {
        XCTAssertNil(APIKeyStore.readAnthropicApiKey())
    }

    func testSaveThenReadRoundTrips() throws {
        try APIKeyStore.saveAnthropicApiKey("sk-ant-test-123")
        XCTAssertEqual(APIKeyStore.readAnthropicApiKey(), "sk-ant-test-123")
    }

    func testSaveCreatesIntermediateDirectories() throws {
        XCTAssertFalse(FileManager.default.fileExists(atPath: keyPath))
        try APIKeyStore.saveAnthropicApiKey("sk-ant-test-123")
        XCTAssertTrue(FileManager.default.fileExists(atPath: keyPath))
    }

    func testSaveTrimsSurroundingWhitespace() throws {
        try APIKeyStore.saveAnthropicApiKey("  sk-ant-test-123\n")
        XCTAssertEqual(APIKeyStore.readAnthropicApiKey(), "sk-ant-test-123")
    }

    func testSaveRejectsEmptyValue() {
        XCTAssertThrowsError(try APIKeyStore.saveAnthropicApiKey("")) { error in
            guard case APIKeyStoreError.empty(let account) = error else {
                return XCTFail("expected .empty, got \(error)")
            }
            XCTAssertEqual(account, APIKeyStore.anthropicApiKeyAccount)
        }
    }

    func testSaveRejectsWhitespaceOnlyValue() {
        XCTAssertThrowsError(try APIKeyStore.saveAnthropicApiKey("   \n\t")) { error in
            guard case APIKeyStoreError.empty(_) = error else {
                return XCTFail("expected .empty, got \(error)")
            }
        }
    }

    func testSaveOverwritesExistingValue() throws {
        try APIKeyStore.saveAnthropicApiKey("first")
        try APIKeyStore.saveAnthropicApiKey("second")
        XCTAssertEqual(APIKeyStore.readAnthropicApiKey(), "second")
    }

    func testClearRemovesStoredValue() throws {
        try APIKeyStore.saveAnthropicApiKey("sk-ant-test-123")
        try APIKeyStore.clearAnthropicApiKey()
        XCTAssertNil(APIKeyStore.readAnthropicApiKey())
        XCTAssertFalse(FileManager.default.fileExists(atPath: keyPath))
    }

    func testClearIsIdempotentWhenNoFileExists() {
        XCTAssertNoThrow(try APIKeyStore.clearAnthropicApiKey())
    }

    func testSavedFileIsOwnerReadWriteOnly() throws {
        try APIKeyStore.saveAnthropicApiKey("sk-ant-test-123")
        let attrs = try FileManager.default.attributesOfItem(atPath: keyPath)
        let perms = (attrs[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(perms.map { $0 & 0o777 }, 0o600)
    }

    func testBedrockReadReturnsNilWhenNoFileExists() {
        XCTAssertNil(APIKeyStore.readBedrockBearerToken())
    }

    func testBedrockSaveThenReadRoundTrips() throws {
        try APIKeyStore.saveBedrockBearerToken("bedrock-test-token")
        XCTAssertEqual(APIKeyStore.readBedrockBearerToken(), "bedrock-test-token")
    }

    func testBedrockSaveTrimsSurroundingWhitespace() throws {
        try APIKeyStore.saveBedrockBearerToken("  bedrock-test-token\n")
        XCTAssertEqual(APIKeyStore.readBedrockBearerToken(), "bedrock-test-token")
    }

    func testBedrockSaveRejectsEmptyValue() {
        XCTAssertThrowsError(try APIKeyStore.saveBedrockBearerToken("")) { error in
            guard case APIKeyStoreError.empty(_) = error else {
                return XCTFail("expected .empty, got \(error)")
            }
        }
    }

    func testBedrockEmptyErrorNamesBedrockToken() {
        XCTAssertThrowsError(try APIKeyStore.saveBedrockBearerToken("   \n")) { error in
            XCTAssertEqual(
                (error as? LocalizedError)?.errorDescription,
                "Bedrock token cannot be empty."
            )
        }
    }

    func testBedrockFileErrorNamesBedrockToken() {
        let error = APIKeyStoreError.fileError(
            account: APIKeyStore.bedrockBearerTokenAccount,
            NSError(domain: "test", code: 1)
        )
        let message = error.errorDescription ?? ""
        XCTAssertTrue(message.contains("Bedrock token"), message)
        XCTAssertFalse(message.contains("API key"), message)
    }

    func testAnthropicEmptyErrorStillNamesAPIKey() {
        XCTAssertThrowsError(try APIKeyStore.saveAnthropicApiKey("")) { error in
            XCTAssertEqual(
                (error as? LocalizedError)?.errorDescription,
                "API key cannot be empty."
            )
        }
    }

    func testBedrockClearRemovesStoredValue() throws {
        try APIKeyStore.saveBedrockBearerToken("bedrock-test-token")
        try APIKeyStore.clearBedrockBearerToken()
        XCTAssertNil(APIKeyStore.readBedrockBearerToken())
        XCTAssertFalse(FileManager.default.fileExists(atPath: bedrockPath))
    }

    func testBedrockClearIsIdempotentWhenNoFileExists() {
        XCTAssertNoThrow(try APIKeyStore.clearBedrockBearerToken())
    }

    func testBedrockSavedFileIsOwnerReadWriteOnly() throws {
        try APIKeyStore.saveBedrockBearerToken("bedrock-test-token")
        let attrs = try FileManager.default.attributesOfItem(atPath: bedrockPath)
        let perms = (attrs[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(perms.map { $0 & 0o777 }, 0o600)
    }

    func testAnthropicAndBedrockAccountsAreIndependent() throws {
        try APIKeyStore.saveAnthropicApiKey("sk-ant-test-123")
        try APIKeyStore.saveBedrockBearerToken("bedrock-test-token")
        XCTAssertEqual(APIKeyStore.readAnthropicApiKey(), "sk-ant-test-123")
        XCTAssertEqual(APIKeyStore.readBedrockBearerToken(), "bedrock-test-token")
        try APIKeyStore.clearAnthropicApiKey()
        XCTAssertNil(APIKeyStore.readAnthropicApiKey())
        XCTAssertEqual(APIKeyStore.readBedrockBearerToken(), "bedrock-test-token")
        XCTAssertTrue(FileManager.default.fileExists(atPath: bedrockPath))
        XCTAssertFalse(FileManager.default.fileExists(atPath: keyPath))
    }

    func testOpenRouterKeyCanBeSavedReplacedAndCleared() throws {
        XCTAssertNil(APIKeyStore.readOpenRouterApiKey())
        try APIKeyStore.saveOpenRouterApiKey("  openrouter-test-first\n")
        XCTAssertEqual(APIKeyStore.readOpenRouterApiKey(), "openrouter-test-first")
        try APIKeyStore.saveOpenRouterApiKey("openrouter-test-second")
        XCTAssertEqual(APIKeyStore.readOpenRouterApiKey(), "openrouter-test-second")
        try APIKeyStore.clearOpenRouterApiKey()
        XCTAssertNil(APIKeyStore.readOpenRouterApiKey())
        XCTAssertFalse(FileManager.default.fileExists(atPath: openRouterPath))
        XCTAssertNoThrow(try APIKeyStore.clearOpenRouterApiKey())
    }

    func testOpenRouterSavedFileIsOwnerReadWriteOnly() throws {
        try APIKeyStore.saveOpenRouterApiKey("openrouter-test-key")
        let attrs = try FileManager.default.attributesOfItem(atPath: openRouterPath)
        let perms = (attrs[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(perms.map { $0 & 0o777 }, 0o600)
    }

    func testOpenRouterEmptyErrorNamesOpenRouterKey() {
        XCTAssertThrowsError(try APIKeyStore.saveOpenRouterApiKey("   \n")) { error in
            XCTAssertEqual(
                (error as? LocalizedError)?.errorDescription,
                "OpenRouter API key cannot be empty."
            )
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: openRouterPath))
    }

    /// With no override set, the key lands where the engine looks for it.
    func testOpenRouterDefaultFileIsTheEngineReadablePath() throws {
        let home = URL(fileURLWithPath: openRouterPath).deletingLastPathComponent().path + "/home"
        let originalHome = ProcessInfo.processInfo.environment["HOME"]
        unsetenv(APIKeyStore.openRouterFileOverrideEnvVar)
        setenv("HOME", home, 1)
        defer {
            if let originalHome {
                setenv("HOME", originalHome, 1)
            } else {
                unsetenv("HOME")
            }
        }
        try APIKeyStore.saveOpenRouterApiKey("openrouter-test-key")
        XCTAssertEqual(
            try String(
                contentsOfFile: home + "/Library/Application Support/Boss/openrouter-api-key",
                encoding: .utf8),
            "openrouter-test-key"
        )
    }

    /// Clearing any one account must leave every other account's secret and
    /// file alone.
    func testNoAccountSharesAnotherAccountsFile() throws {
        let stores: [APIKeyStoreAccount: (
            save: (String) throws -> Void, read: () -> String?, clear: () throws -> Void
        )] = Dictionary(uniqueKeysWithValues: APIKeyStoreAccount.allCases.map { account in
            switch account {
            case .anthropicApiKey:
                return (account, (APIKeyStore.saveAnthropicApiKey,
                                  APIKeyStore.readAnthropicApiKey,
                                  APIKeyStore.clearAnthropicApiKey))
            case .bedrockBearerToken:
                return (account, (APIKeyStore.saveBedrockBearerToken,
                                  APIKeyStore.readBedrockBearerToken,
                                  APIKeyStore.clearBedrockBearerToken))
            case .openRouterApiKey:
                return (account, (APIKeyStore.saveOpenRouterApiKey,
                                  APIKeyStore.readOpenRouterApiKey,
                                  APIKeyStore.clearOpenRouterApiKey))
            }
        })
        for cleared in APIKeyStoreAccount.allCases {
            for account in APIKeyStoreAccount.allCases {
                try stores[account]?.save("secret-for-\(account.rawValue)")
            }
            try stores[cleared]?.clear()
            for account in APIKeyStoreAccount.allCases {
                XCTAssertEqual(
                    stores[account]?.read(),
                    account == cleared ? nil : "secret-for-\(account.rawValue)",
                    "cleared \(cleared.rawValue), read \(account.rawValue)"
                )
            }
        }
    }
}
