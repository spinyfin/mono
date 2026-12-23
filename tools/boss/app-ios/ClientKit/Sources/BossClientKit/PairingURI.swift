import Foundation

/// The engine's network address, written `host:port`. IPv6 literals are bracketed.
public struct EngineEndpoint: Hashable, Sendable, CustomStringConvertible {
    public enum AddressFamily: Sendable {
        case ipv4, ipv6, name
    }

    /// The host, without IPv6 brackets.
    public let host: String
    public let port: Int

    public init?(_ string: String) {
        let host: Substring
        let portText: Substring
        if string.hasPrefix("[") {
            guard let close = string.firstIndex(of: "]") else { return nil }
            host = string[string.index(after: string.startIndex)..<close]
            let rest = string[string.index(after: close)...]
            guard rest.hasPrefix(":"), Self.family(of: String(host)) == .ipv6 else { return nil }
            portText = rest.dropFirst()
        } else {
            guard let colon = string.lastIndex(of: ":") else { return nil }
            host = string[..<colon]
            portText = string[string.index(after: colon)...]
            guard !host.contains(":") else { return nil }
        }
        guard !host.isEmpty,
              !host.contains(where: { $0.isWhitespace || "/?#@[]".contains($0) }),
              portText.allSatisfy({ $0.isASCII && $0.isNumber }),
              let port = Int(portText), (1...65535).contains(port)
        else { return nil }
        self.host = String(host)
        self.port = port
    }

    /// Whether `host` is an IP literal or a name. TLS verifies the two differently,
    /// and IP literals cannot be sent as SNI.
    public var addressFamily: AddressFamily { Self.family(of: host) }

    public var description: String {
        addressFamily == .ipv6 ? "[\(host)]:\(port)" : "\(host):\(port)"
    }

    private static func family(of host: String) -> AddressFamily {
        var ipv4 = in_addr()
        if inet_pton(AF_INET, host, &ipv4) == 1 { return .ipv4 }
        var ipv6 = in6_addr()
        if inet_pton(AF_INET6, host, &ipv6) == 1 { return .ipv6 }
        return .name
    }
}

extension EngineEndpoint: Codable {
    public init(from decoder: any Decoder) throws {
        let container = try decoder.singleValueContainer()
        guard let endpoint = EngineEndpoint(try container.decode(String.self)) else {
            throw DecodingError.dataCorruptedError(in: container, debugDescription: "not a host:port endpoint")
        }
        self = endpoint
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(description)
    }
}

public enum PairingURIError: Error, Equatable, Sendable {
    case notAPairingLink
    case unsupportedVersion
    case malformed
    case duplicateParameter
    case missingParameter(String)
    case invalidEndpoint
    case invalidCertificate
    case invalidInvite
}

/// A parsed `boss-pair://v1?endpoint=…&ca=…&invite=…&name=…` link.
///
/// The link carries a single-use secret, so its string descriptions redact it.
public struct PairingURI: Equatable, Sendable, CustomStringConvertible, CustomDebugStringConvertible {
    public let endpoint: EngineEndpoint
    /// The DER certificate authority to pin. `nil` when the link has no `ca`
    /// parameter: the system trust store then applies. The endpoint hostname is
    /// verified in both cases.
    public let caCertificateDER: Data?
    /// The single-use invite, redeemed verbatim as the pairing token.
    public let invite: String
    public let engineName: String

    public init(parsing link: String) throws {
        let text = link.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let separator = text.range(of: "://"),
              text[..<separator.lowerBound].lowercased() == "boss-pair"
        else { throw PairingURIError.notAPairingLink }
        var rest = text[separator.upperBound...]
        if let fragment = rest.firstIndex(of: "#") {
            rest = rest[..<fragment]
        }
        let queryMark = rest.firstIndex(of: "?")
        let version = queryMark.map { rest[..<$0] } ?? rest
        guard version == "v1" || version == "v1/" else { throw PairingURIError.unsupportedVersion }
        let parameters = try Self.formParameters(queryMark.map { rest[rest.index(after: $0)...] } ?? "")

        func required(_ name: String) throws -> String {
            guard let value = parameters[name]?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !value.isEmpty
            else { throw PairingURIError.missingParameter(name) }
            return value
        }

        guard let endpoint = EngineEndpoint(try required("endpoint")) else {
            throw PairingURIError.invalidEndpoint
        }
        var certificate: Data?
        if let encoded = parameters["ca"] {
            // An empty `ca` is a broken link, not a request for system trust.
            guard let der = Data(base64URLUnpadded: encoded), !der.isEmpty else {
                throw PairingURIError.invalidCertificate
            }
            certificate = der
        }
        let invite = try required("invite")
        guard Data(base64URLUnpadded: invite)?.count == 32 else { throw PairingURIError.invalidInvite }

        self.endpoint = endpoint
        self.caCertificateDER = certificate
        self.invite = invite
        self.engineName = try required("name")
    }

    public var description: String {
        "PairingURI(endpoint: \(endpoint), engineName: \(engineName), invite: <redacted>)"
    }

    public var debugDescription: String { description }

    /// The engine writes the query form-encoded, so `+` means a space.
    private static func formParameters(_ query: Substring) throws -> [String: String] {
        func decode(_ text: Substring) -> String? {
            text.replacingOccurrences(of: "+", with: " ").removingPercentEncoding
        }
        var parameters: [String: String] = [:]
        for pair in query.split(separator: "&") {
            let parts = pair.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            guard let key = decode(parts[0]), let value = decode(parts.count > 1 ? parts[1] : "") else {
                throw PairingURIError.malformed
            }
            guard parameters.updateValue(value, forKey: key) == nil else {
                throw PairingURIError.duplicateParameter
            }
        }
        return parameters
    }
}

extension Data {
    /// Decodes unpadded base64url (RFC 4648 §5). Padding and the standard
    /// alphabet's `+` and `/` are rejected, matching the engine's decoder.
    init?(base64URLUnpadded text: String) {
        let valid = text.utf8.allSatisfy { byte in
            switch byte {
            case UInt8(ascii: "A")...UInt8(ascii: "Z"), UInt8(ascii: "a")...UInt8(ascii: "z"),
                 UInt8(ascii: "0")...UInt8(ascii: "9"), UInt8(ascii: "-"), UInt8(ascii: "_"):
                true
            default:
                false
            }
        }
        guard valid, text.utf8.count % 4 != 1 else { return nil }
        var standard = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        standard += String(repeating: "=", count: (4 - standard.utf8.count % 4) % 4)
        self.init(base64Encoded: standard)
    }
}
