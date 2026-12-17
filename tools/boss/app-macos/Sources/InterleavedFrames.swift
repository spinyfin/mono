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

    /// Feed one line without its newline. Returns the frame it completes.
    mutating func frame(from line: Data) -> (lane: Lane, json: Data)? {
        switch line.first {
        case UInt8(ascii: "!"):
            isInterleaving = true
            return (.overtaking, Data(line.dropFirst()))
        case UInt8(ascii: "+"):
            isInterleaving = true
            partial.append(line.dropFirst())
            return nil
        case UInt8(ascii: "="):
            isInterleaving = true
            partial.append(line.dropFirst())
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
/// are delivered before ordered ones that are still waiting.
struct EngineEventQueue {
    private struct Fifo {
        var events: [EngineEvent] = []
        var next = 0

        mutating func pop() -> EngineEvent? {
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

    mutating func append(_ event: EngineEvent, lane: InterleavedFrameReader.Lane) {
        switch lane {
        case .ordered: ordered.events.append(event)
        case .overtaking: overtaking.events.append(event)
        }
    }

    mutating func pop() -> EngineEvent? { overtaking.pop() ?? ordered.pop() }

    /// Free delivered events before yielding the main actor part way through.
    mutating func dropDelivered() {
        ordered.dropDelivered()
        overtaking.dropDelivered()
    }
}
