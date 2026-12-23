import Foundation
import Security
import Synchronization
import XCTest

@testable import BossClientKit

/// A one-item keychain that remembers what it was asked to store.
private final class FakeKeychain: SecItemBackend {
    struct Item: Sendable {
        var data: Data
        var accessible: String
        var usesDataProtection: Bool
    }

    private let stored = Mutex<Item?>(nil)

    var item: Item? { stored.withLock { $0 } }

    func overwrite(_ data: Data) {
        stored.withLock { $0?.data = data }
    }

    func add(_ attributes: [CFString: Any]) -> OSStatus {
        guard let data = attributes[kSecValueData] as? Data,
              let accessible = attributes[kSecAttrAccessible] as? String
        else { return errSecParam }
        let item = Item(
            data: data,
            accessible: accessible,
            usesDataProtection: attributes[kSecUseDataProtectionKeychain] as? Bool ?? false)
        return stored.withLock { stored in
            guard stored == nil else { return errSecDuplicateItem }
            stored = item
            return errSecSuccess
        }
    }

    func update(_ query: [CFString: Any], _ attributes: [CFString: Any]) -> OSStatus {
        guard let data = attributes[kSecValueData] as? Data else { return errSecParam }
        return stored.withLock { stored in
            guard stored != nil else { return errSecItemNotFound }
            stored?.data = data
            return errSecSuccess
        }
    }

    func copyData(_ query: [CFString: Any]) -> (OSStatus, Data?) {
        stored.withLock { stored in
            stored.map { (errSecSuccess, $0.data) } ?? (errSecItemNotFound, nil)
        }
    }

    func delete(_ query: [CFString: Any]) -> OSStatus {
        stored.withLock { stored in
            guard stored != nil else { return errSecItemNotFound }
            stored = nil
            return errSecSuccess
        }
    }
}

final class KeychainCredentialsStoreTests: XCTestCase {
    private let keychain = FakeKeychain()
    private var store: KeychainCredentialsStore {
        KeychainCredentialsStore(service: "test", backend: keychain)
    }

    private func credentials(token: String) throws -> EngineCredentials {
        EngineCredentials(
            endpoint: try XCTUnwrap(EngineEndpoint("[::1]:9443")),
            caCertificateDER: Data([1, 2, 3]),
            deviceID: "device-1",
            bearerToken: token,
            engineName: "Studio")
    }

    func testSavesReplacesAndForgetsThePairing() throws {
        XCTAssertNil(try store.load())

        try store.save(credentials(token: "boss_dev_one"))
        try store.save(credentials(token: "boss_dev_two"))
        XCTAssertEqual(try store.load(), try credentials(token: "boss_dev_two"))

        try store.delete()
        try store.delete()
        XCTAssertNil(try store.load())
    }

    func testTheItemStaysOnThisDeviceAndIsReadableAfterFirstUnlock() throws {
        try store.save(credentials(token: "boss_dev_one"))

        let item = try XCTUnwrap(keychain.item)
        XCTAssertEqual(item.accessible, kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly as String)
        XCTAssertTrue(item.usesDataProtection)
    }

    func testAnUnreadableItemIsReportedAsCorrupted() throws {
        try store.save(credentials(token: "boss_dev_one"))
        keychain.overwrite(Data("{}".utf8))

        XCTAssertThrowsError(try store.load()) { error in
            XCTAssertEqual(error as? CredentialsStoreError, .corrupted)
        }
    }

    func testDescriptionsRedactTheToken() throws {
        let credentials = try credentials(token: "boss_dev_secret")

        XCTAssertFalse(String(describing: credentials).contains("secret"))
        XCTAssertFalse(String(reflecting: credentials).contains("secret"))
    }
}
