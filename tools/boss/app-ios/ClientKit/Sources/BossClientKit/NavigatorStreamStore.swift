import BossClientProtocol
import GRPCCore

/// One product's board cards, rebuilt from `WatchNavigator` frames.
///
/// The cursor is `(projection epoch, product revision)`. Each delta names the
/// revision it applies to; any other reopens the stream.
public struct NavigatorProjection: StreamProjection {
    public private(set) var epochID: String?
    public private(set) var revision: UInt64 = 0
    /// Cards by section, then by the engine's sort key.
    public private(set) var cards: [Boss_Client_V1_NavigatorCard] = []
    /// Why a snapshot last replaced the cache, when the engine said.
    public private(set) var lastResetReason: Boss_Client_V1_ResetReason?
    /// True once this stream has received at least one `caughtUp` frame.
    public private(set) var hasCaughtUp = false

    public init() {}

    public var resumeCursor: Boss_Client_V1_Cursor? {
        guard let epochID else { return nil }
        var cursor = Boss_Client_V1_Cursor()
        cursor.epochID = epochID
        cursor.seq = revision
        return cursor
    }

    public mutating func prepareForSubscription() {}

    public mutating func apply(_ frame: Boss_Client_V1_NavigatorFrame) -> StreamFrameOutcome {
        guard frame.hasCursor, let body = frame.body else { return .ignored }
        let cursor = frame.cursor

        switch body {
        case .snapshot(let snapshot):
            epochID = cursor.epochID
            revision = cursor.seq
            cards = Self.sorted(snapshot.cards)
            lastResetReason = snapshot.resetReason == .unspecified ? nil : snapshot.resetReason
        case .delta(let delta):
            guard cursor.epochID == epochID, delta.baseSeq == revision else { return .reopen }
            let replaced = Set(delta.removedRootIds).union(delta.upsertedCards.map(\.rootID))
            cards = Self.sorted(cards.filter { !replaced.contains($0.rootID) } + delta.upsertedCards)
            revision = cursor.seq
        case .caughtUp:
            guard cursor.epochID == epochID else { return .reopen }
            revision = cursor.seq
            hasCaughtUp = true
            return .caughtUp
        }
        return .applied
    }

    private static func sorted(_ cards: [Boss_Client_V1_NavigatorCard]) -> [Boss_Client_V1_NavigatorCard] {
        cards.sorted { left, right in
            if left.section != right.section { return left.section.rawValue < right.section.rawValue }
            // The engine defines the order over bytes, not Unicode collation.
            if !left.sortKey.utf8.elementsEqual(right.sortKey.utf8) {
                return left.sortKey.utf8.lexicographicallyPrecedes(right.sortKey.utf8)
            }
            return left.rootID < right.rootID
        }
    }
}

public typealias NavigatorStreamStore = StreamStore<NavigatorProjection>

extension StreamStore where Projection == NavigatorProjection {
    public convenience init(
        productID: String,
        sections: [Boss_Client_V1_NavigatorSection],
        channel: BossChannelManager
    ) {
        self.init(projection: NavigatorProjection(), retrier: Retrier(policy: .untilCancelled)) { cursor, deliver in
            var request = Boss_Client_V1_WatchNavigatorRequest()
            request.productID = productID
            request.sections = sections
            if let cursor { request.resumeCursor = cursor }
            try await channel.withClient { [request] client in
                try await Boss_Client_V1_BoardService.Client(wrapping: client)
                    .watchNavigator(request) { response in
                        for try await frame in response.messages {
                            guard await deliver(frame) else { return }
                        }
                    }
            }
        }
    }
}
