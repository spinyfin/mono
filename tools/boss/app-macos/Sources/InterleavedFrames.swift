import Foundation

/// The app's half of the `interleaved_frames_v1` framing. The engine's half,
/// and the reasons for it, are in `tools/boss/engine/frame-lanes`.
///
/// Every unit is one newline-terminated line. Its first byte says what it is:
///
/// - `{`: a whole ordered frame, as sent without interleaving;
/// - `+`: a fragment of the one ordered frame in progress;
/// - `=`: the last fragment of that frame;
/// - `!`: a whole frame that overtakes the ordered lane.
struct InterleavedFrameReader {
    /// Registered with the engine so that it may send units other than `{`.
    static let capability = "interleaved_frames_v1"

    enum Lane { case ordered, overtaking }

    /// Whether this connection has carried a unit that only an interleaving
    /// engine sends. Such an engine also understands `BulkFlow` lines; an
    /// older one would answer them with an error.
    private(set) var isInterleaving = false
    private var partial = Data()
    /// Largest `partial` has been. It holds one fragmented frame whole and is
    /// in neither decode backlog, so it is memory on top of their bounds.
    private(set) var peakPartialBytes = 0

    /// Feed one line without its newline. Returns the frame it completes.
    mutating func frame(from line: Data) -> (lane: Lane, json: Data)? {
        switch line.first {
        case UInt8(ascii: "!"):
            isInterleaving = true
            return (.overtaking, Data(line.dropFirst()))
        case UInt8(ascii: "+"):
            isInterleaving = true
            partial.append(line.dropFirst())
            peakPartialBytes = max(peakPartialBytes, partial.count)
            return nil
        case UInt8(ascii: "="):
            isInterleaving = true
            partial.append(line.dropFirst())
            peakPartialBytes = max(peakPartialBytes, partial.count)
            defer { partial = Data() }
            return (.ordered, partial)
        default:
            return (.ordered, line)
        }
    }
}

/// Lines the app sends to stop and restart the engine's ordered lane while
/// overtaking frames keep flowing. They are not requests and get no reply.
enum BulkFlow: String {
    case hold = "~hold\n"
    case release = "~release\n"

    var line: Data { Data(rawValue.utf8) }
}

/// Events on their way to the main actor. Those decoded from overtaking frames
/// are delivered before ordered ones that are still waiting, except that a new
/// connection's wait until its `.connected` has been delivered.
struct EngineEventQueue {
    private struct Entry {
        let event: EngineEvent
        let meta: EventStageMeta?
    }

    private struct Fifo {
        var events: [Entry] = []
        var next = 0

        var remaining: Int { events.count - next }

        mutating func pop() -> Entry? {
            guard next < events.count else {
                events.removeAll(keepingCapacity: true)
                next = 0
                return nil
            }
            defer { next += 1 }
            return events[next]
        }

        mutating func dropDelivered() {
            events.removeFirst(next)
            next = 0
        }
    }

    private var ordered = Fifo()
    private var overtaking = Fifo()
    /// Overtaking events of connections whose `.connected` is still waiting,
    /// one batch per connection, oldest first.
    private var held: [[Entry]] = []

    var count: Int { ordered.remaining + overtaking.remaining }

    /// Hold the overtaking events appended from now on until one more
    /// `.connected` has been popped.
    mutating func holdOvertaking() {
        held.append([])
    }

    mutating func append(_ event: EngineEvent, lane: InterleavedFrameReader.Lane, meta: EventStageMeta? = nil) {
        let entry = Entry(event: event, meta: meta)
        switch lane {
        case .ordered: ordered.events.append(entry)
        case .overtaking:
            if held.isEmpty {
                overtaking.events.append(entry)
            } else {
                held[held.count - 1].append(entry)
            }
        }
    }

    mutating func pop() -> EngineEvent? {
        popWithMeta()?.0
    }

    mutating func popWithMeta() -> (EngineEvent, EventStageMeta?)? {
        if let entry = overtaking.pop() { return (entry.event, entry.meta) }
        guard let entry = ordered.pop() else { return nil }
        if case .connected = entry.event, !held.isEmpty {
            overtaking.events.append(contentsOf: held.removeFirst())
        }
        return (entry.event, entry.meta)
    }

    /// Free delivered events before yielding the main actor part way through.
    mutating func dropDelivered() {
        ordered.dropDelivered()
        overtaking.dropDelivered()
    }
}
