import XCTest
@testable import UpdateCore

final class ReleaseManifestTests: XCTestCase {

    private let validSHA = "3f9a0c51d27be8460123456789abcdef0123456789abcdef0123456789abcdef"
    private let secondSHA = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"

    // MARK: Valid parsing

    func testParsesValidManifestAndResolvesURLsUnderBaseOrigin() throws {
        let data = try makeManifestJSON(releases: [
            makeReleaseDict(version: "1.0.1466", sha256: validSHA, size: 378_082_338, notes: "Newest notes"),
            makeReleaseDict(version: "1.0.1465", sha256: secondSHA, size: 370_000_000, notes: "Older notes"),
        ])

        let manifest = try ReleaseManifest.parse(data)

        XCTAssertEqual(manifest.schemaVersion, 1)
        XCTAssertEqual(manifest.product, "boss")
        XCTAssertNotNil(manifest.generatedAt)
        XCTAssertEqual(manifest.releases.count, 2)

        let latest = try XCTUnwrap(manifest.latestRelease)
        XCTAssertEqual(latest.version, VersionTuple(major: 1, minor: 0, patch: 1466))
        XCTAssertEqual(latest.tag, "boss-v1.0.1466")
        XCTAssertEqual(latest.size, 378_082_338)
        XCTAssertEqual(latest.sha256, validSHA)
        XCTAssertEqual(latest.notes, "Newest notes")
        XCTAssertEqual(
            latest.zipURL.absoluteString,
            "https://downloads.dubh.dev/boss/v1.0.1466/3f9a0c51d27be846/Boss-1.0.1466.zip"
        )
        XCTAssertEqual(
            latest.sha256URL.absoluteString,
            "https://downloads.dubh.dev/boss/v1.0.1466/3f9a0c51d27be846/Boss-1.0.1466.zip.sha256"
        )
    }

    func testLatestReleasePicksHighestVersionEvenWhenUnsorted() throws {
        let data = try makeManifestJSON(releases: [
            makeReleaseDict(version: "1.0.9", sha256: secondSHA, size: 100),
            makeReleaseDict(version: "1.0.18", sha256: validSHA, size: 200),
            makeReleaseDict(version: "1.0.12", sha256: secondSHA, size: 150),
        ])

        let manifest = try ReleaseManifest.parse(data)

        XCTAssertEqual(manifest.latestRelease?.version, VersionTuple(major: 1, minor: 0, patch: 18))
    }

    func testIgnoresUnknownFieldsInManifestAndReleases() throws {
        var release = makeReleaseDict(version: "1.0.10", sha256: validSHA, size: 1024)
        release["future_release_field"] = ["nested": true]
        let payload: [String: Any] = [
            "schema_version": 1,
            "product": "boss",
            "generated_at": "2026-12-15T21:04:11Z",
            "future_top_level": "ignored",
            "releases": [release],
        ]
        let data = try JSONSerialization.data(withJSONObject: payload)

        let manifest = try ReleaseManifest.parse(data)

        XCTAssertEqual(manifest.releases.count, 1)
        XCTAssertEqual(manifest.releases[0].version, VersionTuple(major: 1, minor: 0, patch: 10))
    }

    func testEmptyReleaseListIsAccepted() throws {
        let data = try makeManifestJSON(releases: [])

        let manifest = try ReleaseManifest.parse(data)

        XCTAssertTrue(manifest.releases.isEmpty)
        XCTAssertNil(manifest.latestRelease)
    }

    // MARK: Schema & product gating

    func testRejectsHigherSchemaVersion() throws {
        let data = try makeManifestJSON(schemaVersion: 2, releases: [])

        XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
            XCTAssertEqual(error as? ReleaseManifestError, .unsupportedSchemaVersion(2))
        }
    }

    func testRejectsWrongProduct() throws {
        let data = try makeManifestJSON(product: "checkleft", releases: [])

        XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
            XCTAssertEqual(error as? ReleaseManifestError, .unsupportedProduct("checkleft"))
        }
    }

    func testRejectsMalformedJSON() {
        XCTAssertThrowsError(try ReleaseManifest.parse(Data("{not json".utf8))) { error in
            guard case ReleaseManifestError.invalidJSON = error else {
                return XCTFail("expected invalidJSON, got \(error)")
            }
        }
    }

    // MARK: Per-release invariants

    func testRejectsInvalidAndLeadingZeroVersions() throws {
        for badVersion in ["1.0", "1.0.01", "01.0.1", "v1.0.1", "1.0.1-beta"] {
            var release = makeReleaseDict(version: "1.0.1", sha256: validSHA, size: 100)
            release["version"] = badVersion
            let data = try makeManifestJSON(releases: [release])
            XCTAssertThrowsError(try ReleaseManifest.parse(data), "must reject \(badVersion)") { error in
                XCTAssertEqual(error as? ReleaseManifestError, .invalidVersion(badVersion))
            }
        }
    }

    func testRejectsDuplicateVersions() throws {
        let data = try makeManifestJSON(releases: [
            makeReleaseDict(version: "1.0.10", sha256: validSHA, size: 100),
            makeReleaseDict(version: "1.0.10", sha256: secondSHA, size: 100),
        ])

        XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
            XCTAssertEqual(error as? ReleaseManifestError, .duplicateVersion("1.0.10"))
        }
    }

    func testRejectsMismatchedTag() throws {
        var release = makeReleaseDict(version: "1.0.10", sha256: validSHA, size: 100)
        release["tag"] = "boss-v1.0.99"
        let data = try makeManifestJSON(releases: [release])

        XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
            XCTAssertEqual(
                error as? ReleaseManifestError,
                .invalidTag(recorded: "boss-v1.0.99", expected: "boss-v1.0.10")
            )
        }
    }

    func testRejectsZeroOrNegativeSize() throws {
        for size in [0, -5] {
            let data = try makeManifestJSON(releases: [
                makeReleaseDict(version: "1.0.10", sha256: validSHA, size: size),
            ])
            XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
                XCTAssertEqual(error as? ReleaseManifestError, .invalidSize(size))
            }
        }
    }

    func testRejectsInvalidOrUppercaseSHA256() throws {
        for badSHA in [validSHA.uppercased(), "short", String(repeating: "g", count: 64)] {
            var release = makeReleaseDict(version: "1.0.10", sha256: validSHA, size: 100)
            release["sha256"] = badSHA
            let data = try makeManifestJSON(releases: [release])
            XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
                XCTAssertEqual(error as? ReleaseManifestError, .invalidSHA256(badSHA))
            }
        }
    }

    func testRejectsUnexpectedZipKeyAndURLRedirectAttempts() throws {
        let badKeys = [
            "https://evil.example/Boss-1.0.10.zip",
            "../evil/Boss-1.0.10.zip",
            "boss/v1.0.10/0000000000000000/Boss-1.0.10.zip",
            "boss/v1.0.10/3f9a0c51d27be846/Other-1.0.10.zip",
            "/boss/v1.0.10/3f9a0c51d27be846/Boss-1.0.10.zip",
        ]
        for badKey in badKeys {
            var release = makeReleaseDict(version: "1.0.10", sha256: validSHA, size: 100)
            release["zip_key"] = badKey
            let data = try makeManifestJSON(releases: [release])
            XCTAssertThrowsError(try ReleaseManifest.parse(data), "must reject zip_key \(badKey)") { error in
                guard case ReleaseManifestError.invalidZipKey = error else {
                    return XCTFail("expected invalidZipKey for \(badKey), got \(error)")
                }
            }
        }
    }

    func testRejectsUnexpectedSHA256Key() throws {
        var release = makeReleaseDict(version: "1.0.10", sha256: validSHA, size: 100)
        release["sha256_key"] = "boss/v1.0.10/3f9a0c51d27be846/wrong.sha256"
        let data = try makeManifestJSON(releases: [release])

        XCTAssertThrowsError(try ReleaseManifest.parse(data)) { error in
            guard case ReleaseManifestError.invalidSHA256Key = error else {
                return XCTFail("expected invalidSHA256Key, got \(error)")
            }
        }
    }

    func testResolveKeyRejectsTraversalAndLeadingSlash() {
        let base = URL(string: "https://downloads.dubh.dev")!
        XCTAssertNil(ReleaseManifest.resolveKey("", baseURL: base))
        XCTAssertNil(ReleaseManifest.resolveKey("/boss/latest.json", baseURL: base))
        XCTAssertNil(ReleaseManifest.resolveKey("boss/../latest.json", baseURL: base))
        XCTAssertNil(ReleaseManifest.resolveKey("boss/./latest.json", baseURL: base))
        XCTAssertNil(ReleaseManifest.resolveKey("boss//latest.json", baseURL: base))
        XCTAssertEqual(
            ReleaseManifest.resolveKey("boss/latest.json", baseURL: base)?.absoluteString,
            "https://downloads.dubh.dev/boss/latest.json"
        )
    }

    // MARK: Fixtures

    private func makeReleaseDict(
        version: String,
        sha256: String,
        size: Int,
        notes: String? = nil
    ) -> [String: Any] {
        let prefix = String(sha256.prefix(16))
        let zipKey = "boss/v\(version)/\(prefix)/Boss-\(version).zip"
        return [
            "version": version,
            "tag": "boss-v\(version)",
            "commit": String(repeating: "a", count: 40),
            "published_at": "2026-12-15T21:04:09Z",
            "zip_key": zipKey,
            "sha256_key": "\(zipKey).sha256",
            "size": size,
            "sha256": sha256,
            "notes_url": "https://github.com/spinyfin/mono/releases/tag/boss-v\(version)",
            "notes": notes ?? "Notes for \(version)",
        ]
    }

    private func makeManifestJSON(
        schemaVersion: Int = 1,
        product: String = "boss",
        releases: [[String: Any]]
    ) throws -> Data {
        let object: [String: Any] = [
            "schema_version": schemaVersion,
            "product": product,
            "generated_at": "2026-12-15T21:04:11Z",
            "releases": releases,
        ]
        return try JSONSerialization.data(withJSONObject: object)
    }
}
