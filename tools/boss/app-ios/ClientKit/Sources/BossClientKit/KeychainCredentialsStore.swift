import Foundation
import Security

/// What a paired device keeps: where the engine is, how to trust it, and the
/// device's bearer token. String descriptions redact the token.
public struct EngineCredentials: Codable, Equatable, Sendable, CustomStringConvertible, CustomDebugStringConvertible {
    public let endpoint: EngineEndpoint
    /// The pinned DER certificate authority, or `nil` to use system trust.
    public let caCertificateDER: Data?
    public let deviceID: String
    public let bearerToken: String
    public let engineName: String

    public init(
        endpoint: EngineEndpoint,
        caCertificateDER: Data?,
        deviceID: String,
        bearerToken: String,
        engineName: String
    ) {
        self.endpoint = endpoint
        self.caCertificateDER = caCertificateDER
        self.deviceID = deviceID
        self.bearerToken = bearerToken
        self.engineName = engineName
    }

    public var description: String {
        "EngineCredentials(endpoint: \(endpoint), deviceID: \(deviceID), engineName: \(engineName), bearerToken: <redacted>)"
    }

    public var debugDescription: String { description }
}

public protocol CredentialsStore: Sendable {
    /// The stored pairing, or `nil` when this device is not paired.
    func load() throws -> EngineCredentials?
    func save(_ credentials: EngineCredentials) throws
    /// Forgets the pairing. Succeeds when there is none.
    func delete() throws
}

public enum CredentialsStoreError: Error, Equatable, Sendable {
    case keychain(OSStatus)
    /// The stored item does not decode; pair again.
    case corrupted
}

/// The four Security calls the store makes. Unsigned test bundles lack the
/// entitlements for the data protection keychain, so tests substitute these.
protocol SecItemBackend: Sendable {
    func add(_ attributes: [CFString: Any]) -> OSStatus
    func update(_ query: [CFString: Any], _ attributes: [CFString: Any]) -> OSStatus
    func copyData(_ query: [CFString: Any]) -> (OSStatus, Data?)
    func delete(_ query: [CFString: Any]) -> OSStatus
}

struct SystemSecItemBackend: SecItemBackend {
    func add(_ attributes: [CFString: Any]) -> OSStatus {
        SecItemAdd(attributes as CFDictionary, nil)
    }

    func update(_ query: [CFString: Any], _ attributes: [CFString: Any]) -> OSStatus {
        SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
    }

    func copyData(_ query: [CFString: Any]) -> (OSStatus, Data?) {
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        return (status, result as? Data)
    }

    func delete(_ query: [CFString: Any]) -> OSStatus {
        SecItemDelete(query as CFDictionary)
    }
}

/// Keeps the pairing in one generic-password item that stays on this device and
/// is readable after the first unlock, so background refreshes can reconnect.
public struct KeychainCredentialsStore: CredentialsStore {
    private static let account = "paired-engine"
    private let service: String
    private let backend: any SecItemBackend

    public init(service: String = "dev.spinyfin.boss.engine-credentials") {
        self.init(service: service, backend: SystemSecItemBackend())
    }

    init(service: String, backend: any SecItemBackend) {
        self.service = service
        self.backend = backend
    }

    public func load() throws -> EngineCredentials? {
        var query = itemQuery
        query[kSecReturnData] = true
        query[kSecMatchLimit] = kSecMatchLimitOne
        let (status, data) = backend.copyData(query)
        switch status {
        case errSecSuccess:
            guard let data, let credentials = try? JSONDecoder().decode(EngineCredentials.self, from: data) else {
                throw CredentialsStoreError.corrupted
            }
            return credentials
        case errSecItemNotFound:
            return nil
        default:
            throw CredentialsStoreError.keychain(status)
        }
    }

    public func save(_ credentials: EngineCredentials) throws {
        let attributes: [CFString: Any] = [
            kSecValueData: try JSONEncoder().encode(credentials),
            kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]
        var status = backend.update(itemQuery, attributes)
        if status == errSecItemNotFound {
            status = backend.add(itemQuery.merging(attributes) { _, new in new })
            if status == errSecDuplicateItem {
                status = backend.update(itemQuery, attributes)
            }
        }
        guard status == errSecSuccess else { throw CredentialsStoreError.keychain(status) }
    }

    public func delete() throws {
        let status = backend.delete(itemQuery)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw CredentialsStoreError.keychain(status)
        }
    }

    private var itemQuery: [CFString: Any] {
        [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: service,
            kSecAttrAccount: Self.account,
            // Gives macOS the same accessibility semantics as iOS.
            kSecUseDataProtectionKeychain: true,
        ]
    }
}
