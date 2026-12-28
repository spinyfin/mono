import BossClientProtocol
import GRPCCore

/// A coordinator message that is still streaming.
public struct StreamingMessage: Equatable, Sendable {
    public let itemID: String
    public let role: Boss_Client_V1_MessageRole
    public internal(set) var text: String
}

/// One coordinator conversation, rebuilt from `WatchConversation` frames.
///
/// The cursor is `(epoch, seq)`. A snapshot replaces everything. A resume
/// replays changed items, so the cursor only moves once the replay has caught
/// up. A delta whose offset does not match the local text reopens the stream
/// from the last point the durable items are known to be complete.
public struct ConversationProjection: StreamProjection {
    public private(set) var epochID: String?
    /// Durable items in `seq` order.
    public private(set) var items: [Boss_Client_V1_ChatItem] = []
    public private(set) var state = Boss_Client_V1_ConversationState()
    public private(set) var inProgress: StreamingMessage?
    /// Why a snapshot last replaced the cache, when the engine said.
    public private(set) var lastResetReason: Boss_Client_V1_ResetReason?

    /// Everything up to here has been applied.
    private var seenSeq: UInt64 = 0
    /// Every durable item change up to here has been applied.
    private var durableSeq: UInt64 = 0
    private var needsHeal = false
    private var isReplaying = false
    /// The partial text predates this resume and has not been sent again yet.
    private var isInProgressStale = false

    public init() {}

    public var resumeCursor: Boss_Client_V1_Cursor? {
        guard let epochID else { return nil }
        var cursor = Boss_Client_V1_Cursor()
        cursor.epochID = epochID
        cursor.seq = needsHeal ? durableSeq : seenSeq
        return cursor
    }

    /// The subscription that continues from what is held. The view revision
    /// tells the engine whether a clear or restore happened since.
    public func watchRequest(instanceID: String) -> Boss_Client_V1_WatchConversationRequest {
        var request = Boss_Client_V1_WatchConversationRequest()
        request.instanceID = instanceID
        if let resumeCursor { request.resumeCursor = resumeCursor }
        request.viewRevision = state.viewRevision
        return request
    }

    public mutating func prepareForSubscription() {
        isReplaying = epochID != nil
        isInProgressStale = inProgress != nil
    }

    public mutating func apply(_ frame: Boss_Client_V1_ConversationFrame) -> StreamFrameOutcome {
        // Frames from a newer engine may carry bodies this client does not know.
        guard let body = frame.body else { return .ignored }
        guard frame.hasCursor else { return applyIdle(body) }
        let cursor = frame.cursor

        if case .snapshot(let snapshot) = body {
            replace(with: snapshot, at: cursor)
            return .applied
        }
        // Anything else is relative to a snapshot of the same epoch.
        guard cursor.epochID == epochID else { return .reopen }

        switch body {
        case .snapshot:
            return .ignored
        case .item(let item):
            upsert(item)
            if inProgress?.itemID == item.id { inProgress = nil }
            if !isReplaying { durableSeq = max(durableSeq, cursor.seq) }
        case .delta(let delta):
            guard append(delta) else {
                needsHeal = true
                return .reopen
            }
        case .inProgress(let message):
            // Replaces the local partial text, unless the item is already final.
            if !items.contains(where: { $0.id == message.itemID }) {
                inProgress = StreamingMessage(itemID: message.itemID, role: message.role, text: message.text)
                isInProgressStale = false
            }
        case .state(let newState):
            state = newState
        case .caughtUp:
            if isInProgressStale { inProgress = nil }
            isInProgressStale = false
            isReplaying = false
            needsHeal = false
            seenSeq = cursor.seq
            durableSeq = cursor.seq
            return .caughtUp
        }
        if !isReplaying { seenSeq = max(seenSeq, cursor.seq) }
        return .applied
    }

    /// The engine describes a coordinator with no running session in frames
    /// without a cursor. The transcript and cursor stay where they are.
    private mutating func applyIdle(_ body: Boss_Client_V1_ConversationFrame.OneOf_Body) -> StreamFrameOutcome {
        switch body {
        case .state(let newState):
            // Cleared or restored while nothing runs: the held items belong to
            // the old view, so drop them and ask for a snapshot next time.
            if newState.viewRevision != state.viewRevision {
                epochID = nil
                items = []
                inProgress = nil
            }
            state = newState
            return .applied
        case .caughtUp:
            // Nothing is running, so no message is still streaming.
            inProgress = nil
            isInProgressStale = false
            return .caughtUp
        case .snapshot, .item, .delta, .inProgress:
            return .ignored
        }
    }

    private mutating func replace(with snapshot: Boss_Client_V1_ConversationSnapshot, at cursor: Boss_Client_V1_Cursor) {
        epochID = cursor.epochID
        items = snapshot.items
        state = snapshot.state
        inProgress = snapshot.hasInProgress
            ? StreamingMessage(
                itemID: snapshot.inProgress.itemID,
                role: snapshot.inProgress.role,
                text: snapshot.inProgress.text)
            : nil
        lastResetReason = snapshot.resetReason == .unspecified ? nil : snapshot.resetReason
        seenSeq = cursor.seq
        durableSeq = cursor.seq
        needsHeal = false
        isReplaying = false
        isInProgressStale = false
    }

    private mutating func upsert(_ item: Boss_Client_V1_ChatItem) {
        if let index = items.lastIndex(where: { $0.id == item.id }) {
            if item.updatedSeq >= items[index].updatedSeq { items[index] = item }
        } else {
            let index = items.lastIndex(where: { $0.seq <= item.seq }).map { $0 + 1 } ?? 0
            items.insert(item, at: index)
        }
    }

    /// `false` when the delta does not continue the local text.
    private mutating func append(_ delta: Boss_Client_V1_MessageDelta) -> Bool {
        // Late text for a message that has already been finalised.
        if items.contains(where: { $0.id == delta.itemID }) { return true }

        if var message = inProgress, message.itemID == delta.itemID {
            if delta.offset == UInt64(message.text.utf8.count) {
                message.text += delta.text
            } else if delta.offset == 0 {
                message.text = delta.text
            } else {
                return false
            }
            inProgress = message
            isInProgressStale = false
        } else {
            guard delta.offset == 0 else { return false }
            inProgress = StreamingMessage(itemID: delta.itemID, role: .coordinator, text: delta.text)
            isInProgressStale = false
        }
        return true
    }
}

public typealias CoordinatorStreamStore = StreamStore<ConversationProjection>

extension StreamStore where Projection == ConversationProjection {
    public convenience init(instanceID: String, channel: BossChannelManager) {
        self.init(
            retrier: Retrier(policy: .untilCancelled),
            subscribeHolding: { held, deliver in
                let request = held.watchRequest(instanceID: instanceID)
                try await channel.withClient { [request] client in
                    try await Boss_Client_V1_CoordinatorService.Client(wrapping: client)
                        .watchConversation(request) { response in
                            for try await frame in response.messages {
                                guard await deliver(frame) else { return }
                            }
                        }
                }
            },
            projection: ConversationProjection())
    }
}
