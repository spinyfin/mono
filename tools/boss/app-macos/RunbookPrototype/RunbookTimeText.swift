import BossFriendlyDate
import Foundation

/// How a check was started, for the wording of its result.
enum CheckTrigger: String, Codable, Equatable, Sendable {
    case plain
    case onOpen
    case afterCommand
    case automatically
}

/// Turns persisted instants into the prototype's status lines.
enum RunbookTimeText {
    static func checked(_ date: Date, _ trigger: CheckTrigger, now: Date = Date()) -> String {
        let when = FriendlyDate.relative(date, now: now)
        switch trigger {
        case .plain: return "Checked \(when)"
        case .onOpen: return "Checked on open · \(when)"
        case .afterCommand: return "Simulated check after command · \(when)"
        case .automatically: return "Checked automatically · \(when)"
        }
    }

    static func markedDone(_ date: Date, now: Date = Date()) -> String {
        "Marked done \(FriendlyDate.relative(date, now: now))"
    }

    static func failed(_ date: Date, stillFailing: Bool, now: Date = Date()) -> String {
        let when = FriendlyDate.relative(date, now: now)
        return stillFailing ? "Still failing · checked \(when)" : "Failed \(when)"
    }

    static func prepared(_ date: Date, now: Date = Date()) -> String {
        "Prepared \(FriendlyDate.relative(date, now: now))"
    }

    static func handedBack(_ date: Date, now: Date = Date()) -> String {
        "Handed back \(FriendlyDate.relative(date, now: now))"
    }

    /// A relative line followed by the local clock time, for evidence rows.
    static func withClock(_ line: String, _ date: Date, now: Date = Date()) -> String {
        "\(line) (\(FriendlyDate.format(date, now: now, includeTodayLabel: true)))"
    }

    static func exact(_ date: Date) -> String {
        FriendlyDate.absolute(date)
    }
}

extension StepRunState {
    /// The instant behind this state's time line, for hover text.
    var eventTime: Date? {
        switch self {
        case .checked(let at, _, _, _), .markedDoneByOwner(let at), .checkFailed(let at, _, _, _),
             .regressed(_, let at, _, _, _), .needsApproval(_, let at), .agentStuck(let at, _, _):
            at
        case .pending, .checking, .agentPreparing, .agentWorking:
            nil
        }
    }
}
