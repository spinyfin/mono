import BossClientProtocol
import Crypto
import Foundation
import GRPCCore
import GRPCNIOTransportHTTP2Posix
import GRPCProtobuf
import SwiftASN1
import Synchronization
import X509
import XCTest

@testable import BossClientKit

private let invite = String(repeating: "A", count: 43)
private let token = "boss_dev_loopback"

/// A throwaway CA and a server certificate it signed, made fresh for each test.
private struct TestCertificates {
    let authority: [UInt8]
    let server: [UInt8]
    let serverKey: [UInt8]

    init(serverName: GeneralName = .ipAddress(ASN1OctetString(contentBytes: [127, 0, 0, 1]))) throws {
        let now = Date()
        let authorityKey = P256.Signing.PrivateKey()
        let authorityName = try DistinguishedName { CommonName("Boss test CA \(UUID())") }
        let serverKey = P256.Signing.PrivateKey()

        func certificate(
            subject: DistinguishedName, publicKey: P256.Signing.PublicKey, extensions: Certificate.Extensions
        ) throws -> [UInt8] {
            let certificate = try Certificate(
                version: .v3,
                serialNumber: Certificate.SerialNumber(),
                publicKey: .init(publicKey),
                notValidBefore: now.addingTimeInterval(-60),
                notValidAfter: now.addingTimeInterval(3600),
                issuer: authorityName,
                subject: subject,
                signatureAlgorithm: .ecdsaWithSHA256,
                extensions: extensions,
                issuerPrivateKey: .init(authorityKey))
            var serializer = DER.Serializer()
            try serializer.serialize(certificate)
            return serializer.serializedBytes
        }

        authority = try certificate(
            subject: authorityName,
            publicKey: authorityKey.publicKey,
            extensions: try Certificate.Extensions {
                Critical(BasicConstraints.isCertificateAuthority(maxPathLength: 0))
                Critical(KeyUsage(keyCertSign: true))
            })
        server = try certificate(
            subject: try DistinguishedName { CommonName("Boss test engine") },
            publicKey: serverKey.publicKey,
            extensions: try Certificate.Extensions {
                Critical(BasicConstraints.notCertificateAuthority)
                SubjectAlternativeNames([serverName])
                try ExtendedKeyUsage([.serverAuth])
            })
        self.serverKey = Array(serverKey.derRepresentation)
    }
}

/// What the loopback engine saw.
private final class Observed: Sendable {
    struct Record: Sendable {
        var authorization: [String] = []
        var wireEpochs: [String] = []
        var resumedFrom: [UInt64?] = []
    }

    private let record = Mutex(Record())

    var snapshot: Record { record.withLock { $0 } }

    func update(_ change: (inout Record) -> Void) {
        record.withLock { change(&$0) }
    }

    func note(_ metadata: Metadata) {
        update { record in
            record.authorization += Array(metadata[stringValues: "authorization"])
            record.wireEpochs += Array(metadata[stringValues: "x-boss-wire-epoch"])
        }
    }
}

private typealias Server = HTTP2ServerTransport.Posix

private func router(_ observed: Observed) -> RPCRouter<Server> {
    var router = RPCRouter<Server>()
    router.registerHandler(
        forMethod: Boss_Client_V1_SessionService.Method.Handshake.descriptor,
        deserializer: ProtobufDeserializer<Boss_Client_V1_HandshakeRequest>(),
        serializer: ProtobufSerializer<Boss_Client_V1_HandshakeResponse>()
    ) { request, _ in
        observed.note(request.metadata)
        var accepted = Boss_Client_V1_HandshakeAccepted()
        accepted.wireEpoch = 1
        accepted.engineVersion = "loopback"
        var response = Boss_Client_V1_HandshakeResponse()
        response.outcome = .accepted(accepted)
        return StreamingServerResponse(single: ServerResponse(message: response))
    }
    router.registerHandler(
        forMethod: Boss_Client_V1_SessionService.Method.RedeemPairingToken.descriptor,
        deserializer: ProtobufDeserializer<Boss_Client_V1_RedeemPairingTokenRequest>(),
        serializer: ProtobufSerializer<Boss_Client_V1_RedeemPairingTokenResponse>()
    ) { request, _ in
        observed.note(request.metadata)
        let message = try await ServerRequest(stream: request).message
        guard message.pairingToken == invite else {
            throw RPCError(code: .permissionDenied, message: "bad invite")
        }
        var response = Boss_Client_V1_RedeemPairingTokenResponse()
        response.deviceID = "device-\(message.deviceName)"
        response.bearerToken = token
        return StreamingServerResponse(single: ServerResponse(message: response))
    }
    router.registerHandler(
        forMethod: Boss_Client_V1_CoordinatorService.Method.WatchConversation.descriptor,
        deserializer: ProtobufDeserializer<Boss_Client_V1_WatchConversationRequest>(),
        serializer: ProtobufSerializer<Boss_Client_V1_ConversationFrame>()
    ) { request, context in
        let message = try await ServerRequest(stream: request).message
        observed.update { $0.resumedFrom.append(message.hasResumeCursor ? message.resumeCursor.seq : nil) }
        return StreamingServerResponse { writer in
            if !message.hasResumeCursor { try await writer.write(Frames.snapshot(5)) }
            try await writer.write(Frames.caughtUp(5))
            try await context.cancellation.cancelled
            return [:]
        }
    }
    return router
}

private func withLoopbackEngine(
    _ certificates: TestCertificates,
    isolation: isolated (any Actor)? = #isolation,
    _ body: (EngineEndpoint, Observed) async throws -> Void
) async throws {
    let observed = Observed()
    let server = GRPCServer(
        transport: Server(
            address: .ipv4(host: "127.0.0.1", port: 0),
            transportSecurity: .tls(
                certificateChain: [.bytes(certificates.server, format: .der)],
                privateKey: .bytes(certificates.serverKey, format: .der))),
        router: router(observed))
    let serving = Task { try await server.serve() }
    defer { serving.cancel() }
    let address = try await server.listeningAddress
    let port = try XCTUnwrap(address?.ipv4?.port)
    try await body(try XCTUnwrap(EngineEndpoint("127.0.0.1:\(port)")), observed)
}

private let identity = ClientIdentity(platform: "ios", version: "1.0")

private func channel(_ endpoint: EngineEndpoint, trusting authority: [UInt8]?) -> BossChannelManager {
    BossChannelManager(
        credentials: EngineCredentials(
            endpoint: endpoint,
            caCertificateDER: authority.map { Data($0) },
            deviceID: "device",
            bearerToken: token,
            engineName: "loopback"),
        identity: identity)
}

final class ChannelTLSTests: XCTestCase {
    func testConnectsWithThePinnedAuthorityAndSendsTheTokenAndWireEpoch() async throws {
        let certificates = try TestCertificates()
        try await withLoopbackEngine(certificates) { endpoint, observed in
            let channel = channel(endpoint, trusting: certificates.authority)

            try await channel.call(retry: .never) { _ in }

            let engineVersion = await channel.serverInfo?.engineVersion
            XCTAssertEqual(engineVersion, "loopback")
            XCTAssertEqual(observed.snapshot.authorization, ["Bearer \(token)"])
            XCTAssertEqual(observed.snapshot.wireEpochs, ["1"])
            await channel.disconnect()
        }
    }

    func testRefusesACertificateItWasNotToldToTrust() async throws {
        let certificates = try TestCertificates()
        let otherAuthority = try TestCertificates().authority
        try await withLoopbackEngine(certificates) { endpoint, observed in
            // Neither a different pinned authority nor the system store vouches for it.
            for authority in [otherAuthority, nil] {
                await assertUnreachable(channel(endpoint, trusting: authority))
            }
            XCTAssertEqual(observed.snapshot.authorization, [])
        }
    }

    func testAPinnedAuthorityStillHasToNameTheAddress() async throws {
        let certificates = try TestCertificates(serverName: .dnsName("elsewhere.invalid"))
        try await withLoopbackEngine(certificates) { endpoint, observed in
            await assertUnreachable(channel(endpoint, trusting: certificates.authority))
            XCTAssertEqual(observed.snapshot.authorization, [])
        }
    }

    func testPairingRedeemsTheInviteWithoutABearerToken() async throws {
        let certificates = try TestCertificates()
        try await withLoopbackEngine(certificates) { endpoint, observed in
            let authority = Data(certificates.authority).base64EncodedString()
                .replacingOccurrences(of: "+", with: "-")
                .replacingOccurrences(of: "/", with: "_")
                .replacingOccurrences(of: "=", with: "")
            let link = try PairingURI(
                parsing: "boss-pair://v1?endpoint=\(endpoint)&ca=\(authority)&invite=\(invite)&name=Studio")

            let credentials = try await BossChannelManager.redeem(link, deviceName: "phone", identity: identity)

            XCTAssertEqual(credentials.deviceID, "device-phone")
            XCTAssertEqual(credentials.bearerToken, token)
            XCTAssertEqual(credentials.caCertificateDER, Data(certificates.authority))
            XCTAssertEqual(observed.snapshot.authorization, [])
            XCTAssertEqual(observed.snapshot.wireEpochs, ["1"])
        }
    }

    @MainActor
    func testAStreamResumesFromItsCursorAfterADisconnect() async throws {
        let certificates = try TestCertificates()
        try await withLoopbackEngine(certificates) { endpoint, observed in
            let channel = channel(endpoint, trusting: certificates.authority)
            let store = CoordinatorStreamStore(instanceID: "instance", channel: channel)
            let run = Task { await store.run() }
            defer { run.cancel() }
            try await waitUntil { store.status == .live }

            await channel.disconnect()
            try await waitUntil { observed.snapshot.resumedFrom.count == 2 && store.status == .live }

            XCTAssertEqual(observed.snapshot.resumedFrom, [nil, 5])
            run.cancel()
            await run.value
            await channel.disconnect()
        }
    }

    private func assertUnreachable(_ channel: BossChannelManager) async {
        do {
            try await channel.call(retry: .never) { _ in }
            XCTFail("the TLS handshake should have failed")
        } catch {
            XCTAssertEqual((error as? RPCError)?.code, .unavailable, "\(error)")
        }
        await channel.disconnect()
    }

    @MainActor
    private func waitUntil(_ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(20)
        while !condition() {
            guard ContinuousClock.now < deadline else { return XCTFail("timed out") }
            try await Task.sleep(for: .milliseconds(10))
        }
    }
}
