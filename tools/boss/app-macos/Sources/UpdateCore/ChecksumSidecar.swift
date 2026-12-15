import Foundation

// MARK: - Kill switch

/// Runtime kill switch for release-checksum enforcement, stored app-side in
/// `UserDefaults` (the updater's own settings mechanism). It is read at staging
/// time, when the engine may not be running, so `defaults write` can turn
/// verification off without a code change or rebuild. Absent key means ON.
enum ChecksumVerificationSetting {
    static let key = "boss.update.checksumVerification"

    static func isEnabled(in defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: key) as? Bool ?? true
    }
}

// MARK: - Sidecar parsing

/// Why a `<asset>.sha256` sidecar could not be used. Messages read as a sentence
/// because they reach the updater's failure path.
enum ChecksumSidecarError: Error, Equatable, CustomStringConvertible {
    case empty
    case multipleEntries
    case malformed
    case filenameMismatch(recorded: String, expected: String)
    case invalidDigest
    case nonUTF8

    var description: String {
        switch self {
        case .empty:
            return "checksum sidecar is empty"
        case .multipleEntries:
            return "checksum sidecar must contain exactly one checksum"
        case .malformed:
            return "checksum sidecar is not in sha256sum format"
        case .filenameMismatch(let recorded, let expected):
            return "checksum sidecar names \"\(recorded)\", expected \"\(expected)\""
        case .invalidDigest:
            return "checksum sidecar has an invalid SHA-256 digest"
        case .nonUTF8:
            return "checksum sidecar is not valid UTF-8"
        }
    }
}

/// Parser for the release tool's `sha256sum` sidecars:
///
///     <64 hex digits>  <asset name>\n
///
/// Mirrors `checksum_from_sidecar` in `tools/release/src/commands.rs`: one entry,
/// exactly two spaces between digest and name, the name must be the asset being
/// verified, and the digest must be 64 ASCII hex digits (case-insensitive).
enum ChecksumSidecar {
    static func parse(_ data: Data, expectedAssetName: String) throws -> String {
        guard let contents = String(data: data, encoding: .utf8) else {
            throw ChecksumSidecarError.nonUTF8
        }
        // Match Rust's `str::lines()`: split on `\n`, drop the final terminator's
        // empty tail, and recognize CRLF as a single line terminator.
        var lines = contents.replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        if lines.last == "" { lines.removeLast() }
        guard let first = lines.first else { throw ChecksumSidecarError.empty }
        guard lines.dropFirst().allSatisfy({ $0.isEmpty }) else {
            throw ChecksumSidecarError.multipleEntries
        }
        let line = first

        guard let separator = line.range(of: "  ") else {
            throw ChecksumSidecarError.malformed
        }
        let checksum = String(line[..<separator.lowerBound])
        let recordedName = String(line[separator.upperBound...])
        guard recordedName == expectedAssetName else {
            throw ChecksumSidecarError.filenameMismatch(
                recorded: recordedName, expected: expectedAssetName)
        }
        guard checksum.count == 64, checksum.allSatisfy({ $0.isASCII && $0.isHexDigit }) else {
            throw ChecksumSidecarError.invalidDigest
        }
        return checksum.lowercased()
    }
}

// MARK: - Sidecar fetch

/// Downloads the `<asset>.sha256` sidecar for one release asset. Injectable so
/// tests never touch the network.
struct ChecksumSidecarFetcher: Sendable {
    let fetch: @Sendable (_ url: URL) async throws -> Data

    static let live = ChecksumSidecarFetcher { url in
        var request = URLRequest(url: url)
        request.setValue("application/octet-stream", forHTTPHeaderField: "Accept")
        let version = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown"
        request.setValue("Boss/\(version)", forHTTPHeaderField: "User-Agent")
        request.timeoutInterval = 30
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw URLError(.badServerResponse)
        }
        guard (200..<300).contains(http.statusCode) else {
            throw ChecksumSidecarFetchError(status: http.statusCode)
        }
        return data
    }
}

struct ChecksumSidecarFetchError: Error, Equatable, CustomStringConvertible {
    let status: Int
    var description: String {
        "checksum sidecar download failed with HTTP \(status)"
    }
}
