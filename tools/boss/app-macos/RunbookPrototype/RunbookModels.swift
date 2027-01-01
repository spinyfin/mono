import Foundation

enum TerminalPlacement: String, CaseIterable, Codable, Identifiable, Sendable {
    case below = "Below"
    case beside = "Beside"
    case drawer = "Drawer"

    var id: String { rawValue }

    var icon: String {
        switch self {
        case .below: "rectangle.bottomthird.inset.filled"
        case .beside: "rectangle.rightthird.inset.filled"
        case .drawer: "dock.rectangle"
        }
    }

    var shortHint: String {
        switch self {
        case .below: "Docked below the step"
        case .beside: "Split beside the step"
        case .drawer: "Slide-up drawer"
        }
    }
}

enum RunbookDesign: String, CaseIterable, Codable, Identifiable, Sendable {
    case inPlace = "In-Place List"
    case workbench = "Split Workbench"
    case focusedGuide = "Focused Guide"
    case splitLanes = "Your Queue vs Agents"

    var id: String { rawValue }

    var shortcutNumber: Int {
        switch self {
        case .inPlace: 1
        case .workbench: 2
        case .focusedGuide: 3
        case .splitLanes: 4
        }
    }

    var defaultTerminalPlacement: TerminalPlacement {
        switch self {
        case .inPlace: .beside
        case .workbench: .below
        case .focusedGuide: .below
        case .splitLanes: .drawer
        }
    }

    var subtitle: String {
        switch self {
        case .inPlace:
            "Steps open in place in document order; finished steps fold to one line."
        case .workbench:
            "Full step outline stays visible on the left; instructions, evidence, and actions sit on the right."
        case .focusedGuide:
            "One active step on stage at a time, with the rest shown as clickable progress."
        case .splitLanes:
            "What needs you right now is separated from what agents are doing and what is finished."
        }
    }

    var icon: String {
        switch self {
        case .inPlace: "list.bullet.indent"
        case .workbench: "sidebar.left"
        case .focusedGuide: "rectangle.center.inset.filled"
        case .splitLanes: "rectangle.split.2x1"
        }
    }
}

enum PrototypeAppearance: String, CaseIterable, Codable, Identifiable, Sendable {
    case light = "Light"
    case dark = "Dark"

    var id: String { rawValue }
}

enum RunbookSituation: Int, CaseIterable, Codable, Identifiable, Sendable {
    case justOpened = 1
    case halfDone = 2
    case failedAndRegressed = 3
    case needsApproval = 4
    case everythingDone = 5

    var id: Int { rawValue }

    var menuTitle: String {
        switch self {
        case .justOpened:
            "1. Just opened (some already true)"
        case .halfDone:
            "2. Half done (owner + agent + waiting)"
        case .failedAndRegressed:
            "3. Failed check & step no longer true"
        case .needsApproval:
            "4. Agent change needs approval"
        case .everythingDone:
            "5. Everything done"
        }
    }
}

enum StepActor: Codable, Equatable, Sendable {
    case owner(whereLabel: String)
    case agent
    case either(whereLabel: String)

    var canAgentRun: Bool {
        switch self {
        case .owner: false
        case .agent, .either: true
        }
    }

    var canOwnerDo: Bool {
        switch self {
        case .owner, .either: true
        case .agent: false
        }
    }

    var shortLabel: String {
        switch self {
        case .owner(let whereLabel):
            "You · \(whereLabel)"
        case .agent:
            "Agent can do"
        case .either(let whereLabel):
            "Agent or you · \(whereLabel)"
        }
    }
}

enum StepCheckSpec: Codable, Equatable, Sendable {
    case automatic(
        source: String,
        whatItChecks: String,
        passingObservation: String,
        sampleFailureReason: String
    )
    case notCheckable(reason: String)

    var isAutomatic: Bool {
        switch self {
        case .automatic: true
        case .notCheckable: false
        }
    }

    var uncheckableReason: String? {
        switch self {
        case .automatic: nil
        case .notCheckable(let reason): reason
        }
    }
}

struct ApprovalProposal: Codable, Equatable, Sendable {
    let summaryTitle: String
    let serviceWhere: String
    let changesInPlainWords: [String]
    let safetyAndUndo: String
    let exactRequests: [String]
}

struct AgentActionSpec: Codable, Equatable, Sendable {
    let buttonTitle: String
    let prepDescription: String
    let progressStages: [String]
    let approvalIfExternal: ApprovalProposal?
    let stuckSampleDoneSoFar: String
    let stuckSampleWhatIsLeft: String
}

struct StepLink: Codable, Equatable, Identifiable, Sendable {
    let label: String
    let url: String

    var id: String { "\(label)|\(url)" }
}

struct StepSnippet: Codable, Equatable, Identifiable, Sendable {
    let label: String
    let code: String
    let isShellCommand: Bool

    init(label: String, code: String, isShellCommand: Bool = true) {
        self.label = label
        self.code = code
        self.isShellCommand = isShellCommand
    }

    var id: String { "\(label)|\(code)" }
}

struct RemoteHostSessionSpec: Codable, Equatable, Sendable {
    let hostName: String
    let buttonLabel: String
    let sshCommand: String
}

struct StepQuestionSample: Codable, Equatable, Identifiable, Sendable {
    let question: String
    let answer: String

    var id: String { question }
}

struct QuestionExchange: Codable, Equatable, Identifiable, Sendable {
    let id: UUID
    let question: String
    var selectedTerminalExcerpt: String?
    let answer: String
    let askedAt: Date

    /// The terminal excerpt is left out: it stays in memory and is never written to disk.
    private enum CodingKeys: String, CodingKey {
        case id, question, answer, askedAt
    }

    init(
        id: UUID = UUID(),
        question: String,
        selectedTerminalExcerpt: String? = nil,
        answer: String,
        askedAt: Date
    ) {
        self.id = id
        self.question = question
        self.selectedTerminalExcerpt = selectedTerminalExcerpt
        self.answer = answer
        self.askedAt = askedAt
    }
}

struct RunbookStepDefinition: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let code: String
    let section: String
    let title: String
    let actor: StepActor
    let prerequisiteIDs: [String]
    let instructions: [String]
    let links: [StepLink]
    let snippets: [StepSnippet]
    let checkSpec: StepCheckSpec
    let agentSpec: AgentActionSpec?
    let externalCompletionHint: String?
    let sampleQuestions: [StepQuestionSample]
}

struct RunbookDefinition: Codable, Equatable, Identifiable, Sendable {
    let id: String
    let shortPickerTitle: String
    let title: String
    let project: String
    let sourcePath: String
    let intro: String
    let remoteHostSession: RemoteHostSessionSpec?
    let steps: [RunbookStepDefinition]

    init(
        id: String,
        shortPickerTitle: String,
        title: String,
        project: String,
        sourcePath: String,
        intro: String,
        remoteHostSession: RemoteHostSessionSpec? = nil,
        steps: [RunbookStepDefinition]
    ) {
        self.id = id
        self.shortPickerTitle = shortPickerTitle
        self.title = title
        self.project = project
        self.sourcePath = sourcePath
        self.intro = intro
        self.remoteHostSession = remoteHostSession
        self.steps = steps
    }

    var sections: [String] {
        var seen = Set<String>()
        var ordered: [String] = []
        for step in steps where seen.insert(step.section).inserted {
            ordered.append(step.section)
        }
        return ordered
    }
}

enum StepRunState: Codable, Equatable, Sendable {
    case pending(note: String?)
    case checking(reason: String)
    case checked(at: Date, trigger: CheckTrigger, observed: String, source: String)
    case markedDoneByOwner(at: Date)
    case checkFailed(at: Date, stillFailing: Bool, reason: String, source: String)
    case regressed(wasTrueAt: Date, failedAt: Date, stillFailing: Bool, reason: String, source: String)
    case agentPreparing(detail: String)
    case needsApproval(proposal: ApprovalProposal, preparedAt: Date)
    case agentWorking(stageText: String, fraction: Double, finishedActionAwaitingCheck: Bool)
    case agentStuck(at: Date, doneSoFar: String, whatIsLeft: String)

    var isSatisfied: Bool {
        switch self {
        case .checked, .markedDoneByOwner:
            true
        default:
            false
        }
    }

    var isCheckedTruth: Bool {
        if case .checked = self { return true }
        return false
    }

    var isOwnerClaim: Bool {
        if case .markedDoneByOwner = self { return true }
        return false
    }

    var isAgentBusy: Bool {
        switch self {
        case .agentPreparing, .agentWorking:
            true
        default:
            false
        }
    }

    var isUrgentProblemOrApproval: Bool {
        switch self {
        case .needsApproval, .regressed, .checkFailed, .agentStuck:
            true
        default:
            false
        }
    }
}

enum EffectiveStepCategory: Equatable, Sendable {
    case needsApproval
    case wasTrueNowFailing
    case failedOrStuck
    case waitingForOwner
    case readyForAgent
    case agentWorking
    case checking
    case cannotStartYet(waitingOnCodes: [String])
    case markedDoneNotChecked
    case checkedAndTrue

    var needsOwnerNow: Bool {
        switch self {
        case .needsApproval, .wasTrueNowFailing, .failedOrStuck, .waitingForOwner:
            true
        default:
            false
        }
    }

    var shortPlainLabel: String {
        switch self {
        case .needsApproval:
            "Needs your approval"
        case .wasTrueNowFailing:
            "Was true, no longer passes"
        case .failedOrStuck:
            "Needs fix"
        case .waitingForOwner:
            "Your turn"
        case .readyForAgent:
            "Ready for agent"
        case .agentWorking:
            "Agent working"
        case .checking:
            "Checking…"
        case .cannotStartYet(let codes):
            "Cannot start yet · Waiting for \(codes.joined(separator: ", "))"
        case .markedDoneNotChecked:
            "Marked done by you · Not checked"
        case .checkedAndTrue:
            "Checked"
        }
    }
}

struct PersistedRunbookSession: Codable, Equatable, Sendable {
    var situation: RunbookSituation
    var selectedStepID: String
    var stepStates: [String: StepRunState]
    var questionsByStep: [String: [QuestionExchange]]
    var expandedEvidenceStepIDs: [String]
}

/// Persisted UI and runbook state. Never stores terminal output, terminal scrollback,
/// or anything typed in the private Ghostty terminal.
struct PersistedPrototypeSnapshot: Codable, Equatable, Sendable {
    static let currentSchemaVersion = 2
    var schemaVersion: Int = PersistedPrototypeSnapshot.currentSchemaVersion
    var design: RunbookDesign
    var appearance: PrototypeAppearance
    var activeRunbookID: String
    var showsSidebar: Bool
    var showsNeedsAttentionOverview: Bool
    var terminalOpen: Bool = false
    var terminalPlacementOverride: TerminalPlacement? = nil
    var terminalAutoCheckOnFinish: Bool = true
    var sessionsByRunbook: [String: PersistedRunbookSession]
}

struct PrototypeError: Error, CustomStringConvertible, Sendable {
    let description: String
    init(_ description: String) { self.description = description }
}
