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
        setenv(APIKeyStore.fileOverrideEnvVar, keyPath, 1)
        setenv(APIKeyStore.bedrockFileOverrideEnvVar, bedrockPath, 1)
    }

    override func tearDown() {
        unsetenv(APIKeyStore.fileOverrideEnvVar)
        unsetenv(APIKeyStore.bedrockFileOverrideEnvVar)
        if let keyPath {
            // Remove the whole temp tree, not just the file.
            let root = URL(fileURLWithPath: keyPath)
                .deletingLastPathComponent()
                .deletingLastPathComponent()
            try? FileManager.default.removeItem(at: root)
        }
        keyPath = nil
        bedrockPath = nil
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
}
