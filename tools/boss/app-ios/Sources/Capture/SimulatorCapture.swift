// Fixtures never ship to a physical device. macOS is included for unit tests.
#if targetEnvironment(simulator) || os(macOS)
import BossClientKit
import BossClientProtocol
import Foundation
import GRPCCore
import Observation
import SwiftUI
import Synchronization

/// Launch-argument fixtures for Simulator screenshots.
///
/// Injects a `CredentialsStore`, in-memory product preference, clipboard,
/// redeem handler, status `watch` and chat transport at `AppModel`'s
/// initializer. None of them dial the engine, so screenshots taken this way
/// do not show a live connection. Pass:
///
/// `--capture-scene <name> [--capture-appearance light|dark]`
@MainActor
@Observable
final class SimulatorCapture {
    enum Scene: String, CaseIterable, Sendable {
        case pairingFresh = "pairing-fresh"
        case pairingExpired = "pairing-expired"
        case pairingLoadFailed = "pairing-load-failed"
        case qrScanner = "qr-scanner"
        case tabsChat = "tabs-chat"
        case tabsInProgress = "tabs-in-progress"
        case tabsReady = "tabs-ready"
        case reviewBothSections = "review-both-sections"
        case reviewReadyOnly = "review-ready-only"
        case reviewQuestionsOnly = "review-questions-only"
        case reviewEmpty = "review-empty"
        case reviewNoCapability = "review-no-capability"
        case questionYesNo = "question-yes-no"
        case questionYesNoWait = "question-yes-no-wait"
        case questionMultipleChoice = "question-multiple-choice"
        case questionPerItemChoice = "question-per-item-choice"
        case questionPerItemComplete = "question-per-item-complete"
        case questionCreatePrereq = "question-create-prereq"
        case questionLinkPrereq = "question-link-prereq"
        case questionPreparing = "question-preparing"
        case questionResolved = "question-resolved"
        case questionConfirmation = "question-confirmation"
        case questionSending = "question-sending"
        case questionFailed = "question-failed"
        case questionConnectionLost = "question-connection-lost"
        case questionAlreadyAnswered = "question-already-answered"
        case questionNoLongerOpen = "question-no-longer-open"
        case questionAnsweringOff = "question-answering-off"
        case questionStuckPlan = "question-stuck-plan"
        case questionStuckPlanChoices = "question-stuck-plan-choices"
        case questionStuckPlanExpanded = "question-stuck-plan-expanded"
        case questionStuckPlanFindings = "question-stuck-plan-findings"
        case tabsMerging = "tabs-merging"
        case mergingSingle = "merging-single"
        case mergingEmpty = "merging-empty"
        case mergingUnavailable = "merging-unavailable"
        case chatAttachments = "chat-attachments"
        case chatCleared = "chat-cleared"
        case chatLargeMessageOpen = "chat-large-message-open"
        case chatLargeMessages = "chat-large-messages"
        case chatKeyboardSend = "chat-keyboard-send"
        case chatScrollStress = "chat-scroll-stress"
        case chatWorking = "chat-working"
        case chatStopping = "chat-stopping"
        case chatStopFailed = "chat-stop-failed"
        case chatAgentsNone = "chat-agents-none"
        case chatAgentsOne = "chat-agents-one"
        case chatAgentsSeveral = "chat-agents-several"
        case chatAgentsExpanded = "chat-agents-expanded"
        case chatAgentsList = "chat-agents-list"
        case chatAgentsOutsideWindow = "chat-agents-outside-window"
        case chatAgentsPartialWindow = "chat-agents-partial-window"
        case chatAgentsLimitedRoster = "chat-agents-limited-roster"
        case bannerConnecting = "banner-connecting"
        case bannerLive = "banner-live"
        case bannerUnavailable = "banner-unavailable"
        case sessionSheet = "session-sheet"
        case sessionUnpair = "session-unpair"
        case sessionUnavailable = "session-unavailable"
        case workDetailReadyGuide = "work-detail-ready-guide"
        case workDetailReadyGuideMiddle = "work-detail-ready-guide-middle"
        case workDetailDetailsGuideEnd = "work-detail-details-guide-end"
        case workDetailReadyGuideEnd = "work-detail-ready-guide-end"
        case workDetailReadyNoMergeCapability = "work-detail-ready-no-merge-capability"
        case workDetailOutdatedGuide = "work-detail-outdated-guide"
        case workDetailNoGuide = "work-detail-no-guide"
        case workDetailHeadChanged = "work-detail-head-changed"
        case workDetailMergeConfirmation = "work-detail-merge-confirmation"
        case workDetailMergeSending = "work-detail-merge-sending"
        case workDetailMergeRefused = "work-detail-merge-refused"
        case workDetailMergeConnectionLost = "work-detail-merge-connection-lost"
        case workDetailMergeInProgress = "work-detail-merge-in-progress"
        case workDetailMergeBlocked = "work-detail-merge-blocked"
        case workDetailMergeDroppedOut = "work-detail-merge-dropped-out"
        case workDetailQuestionDismissed = "work-detail-question-dismissed"
        case workDetailQuestionOpen = "work-detail-question-open"
        case workDetailNoScreenshots = "work-detail-no-screenshots"
        case workDetailOneScreenshot = "work-detail-one-screenshot"
        case workDetailManyScreenshots = "work-detail-many-screenshots"
        case workDetailScreenshotPair = "work-detail-screenshot-pair"
        case workDetailScreenshotViewer = "work-detail-screenshot-viewer"
        case workDetailScreenshotLoading = "work-detail-screenshot-loading"
        case workDetailScreenshotFailed = "work-detail-screenshot-failed"
        case workDetailScreenshotImageLoading = "work-detail-screenshot-image-loading"
        case workDetailScreenshotImageFailed = "work-detail-screenshot-image-failed"
        case workDetailScreenshotRemoved = "work-detail-screenshot-removed"
        case workDetailFullSizeScroll = "work-detail-full-size-scroll"
        case workDetailDocument = "work-detail-document"
        case workDetailDocumentError = "work-detail-document-error"
        case workDetailGuideAbsent = "work-detail-guide-absent"
        case workDetailPlanDecisions = "work-detail-plan-decisions"
        case workDetailPlanSizeOnly = "work-detail-plan-size-only"
        case workDetailPlanConfirmation = "work-detail-plan-confirmation"
        case workDetailPlanStale = "work-detail-plan-stale"
        case workDetailPlanMergeRequested = "work-detail-plan-merge-requested"
    }

    let scene: Scene
    var flags: SimulatorCaptureFlags

    init(scene: Scene, appearance: ColorScheme? = nil, dynamicTypeSize: DynamicTypeSize? = nil) {
        self.scene = scene
        let tab: ShellTab
        switch scene {
        case .tabsInProgress, .workDetailDetailsGuideEnd: tab = .inProgress
        case .tabsMerging, .mergingSingle, .mergingEmpty, .mergingUnavailable: tab = .merging
        case .tabsReady, .reviewBothSections, .reviewReadyOnly, .reviewQuestionsOnly,
            .reviewEmpty, .reviewNoCapability,
            .questionYesNo, .questionYesNoWait, .questionMultipleChoice, .questionPerItemChoice,
            .questionPerItemComplete, .questionCreatePrereq, .questionLinkPrereq, .questionPreparing,
            .questionResolved, .questionConfirmation, .questionSending, .questionFailed,
            .questionConnectionLost, .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff,
            .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded, .questionStuckPlanFindings,
            .workDetailReadyGuide, .workDetailReadyGuideMiddle, .workDetailReadyGuideEnd,
            .workDetailReadyNoMergeCapability, .workDetailOutdatedGuide, .workDetailNoGuide,
            .workDetailMergeConfirmation, .workDetailMergeSending, .workDetailMergeRefused,
            .workDetailMergeConnectionLost, .workDetailMergeInProgress,
            .workDetailMergeBlocked, .workDetailMergeDroppedOut,
            .workDetailQuestionDismissed, .workDetailQuestionOpen,
            .workDetailNoScreenshots, .workDetailOneScreenshot,
            .workDetailManyScreenshots, .workDetailScreenshotPair,
            .workDetailScreenshotViewer, .workDetailScreenshotLoading,
            .workDetailScreenshotFailed, .workDetailScreenshotImageLoading,
            .workDetailScreenshotImageFailed, .workDetailScreenshotRemoved,
            .workDetailFullSizeScroll,
            .workDetailDocument, .workDetailDocumentError, .workDetailGuideAbsent, .workDetailHeadChanged,
            .workDetailPlanDecisions, .workDetailPlanSizeOnly, .workDetailPlanConfirmation,
            .workDetailPlanStale, .workDetailPlanMergeRequested:
            tab = .ready
        default: tab = .chat
        }
        let presentedRoot: String?
        switch scene {
        case .workDetailDetailsGuideEnd: presentedRoot = FixtureBoardTransport.detailsGuideRootID
        case .workDetailReadyGuide, .workDetailReadyGuideMiddle, .workDetailReadyGuideEnd,
            .workDetailReadyNoMergeCapability, .workDetailMergeConfirmation,
            .workDetailMergeSending, .workDetailMergeRefused, .workDetailMergeConnectionLost,
            .workDetailNoScreenshots, .workDetailOneScreenshot,
            .workDetailManyScreenshots, .workDetailScreenshotPair,
            .workDetailScreenshotViewer, .workDetailScreenshotLoading,
            .workDetailScreenshotFailed, .workDetailScreenshotImageLoading,
            .workDetailScreenshotImageFailed, .workDetailScreenshotRemoved,
            .workDetailFullSizeScroll, .workDetailHeadChanged,
            .workDetailPlanDecisions, .workDetailPlanSizeOnly, .workDetailPlanConfirmation,
            .workDetailPlanStale, .workDetailPlanMergeRequested:
            presentedRoot = FixtureBoardTransport.readyGuideRootID
        case .workDetailOutdatedGuide: presentedRoot = FixtureBoardTransport.outdatedRootID
        case .workDetailNoGuide: presentedRoot = FixtureBoardTransport.noGuideRootID
        case .workDetailMergeInProgress: presentedRoot = FixtureBoardTransport.mergeInProgressRootID
        case .workDetailMergeBlocked: presentedRoot = FixtureBoardTransport.mergeBlockedRootID
        case .workDetailMergeDroppedOut: presentedRoot = FixtureBoardTransport.mergeDroppedOutRootID
        case .workDetailQuestionDismissed: presentedRoot = FixtureBoardTransport.questionDismissedRootID
        case .workDetailQuestionOpen: presentedRoot = FixtureBoardTransport.questionOpenMergeRootID
        case .questionYesNo, .questionSending, .questionFailed, .questionConnectionLost,
            .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff:
            presentedRoot = FixtureBoardTransport.questionYesNoRootID
        case .questionYesNoWait, .questionConfirmation:
            presentedRoot = FixtureBoardTransport.questionYesNoWaitRootID
        case .questionMultipleChoice: presentedRoot = FixtureBoardTransport.questionMultipleChoiceRootID
        case .questionPerItemChoice, .questionPerItemComplete:
            presentedRoot = FixtureBoardTransport.questionPerItemChoiceRootID
        case .questionCreatePrereq: presentedRoot = FixtureBoardTransport.questionCreatePrereqRootID
        case .questionLinkPrereq: presentedRoot = FixtureBoardTransport.questionLinkPrereqRootID
        case .questionPreparing: presentedRoot = FixtureBoardTransport.questionPreparingRootID
        case .questionResolved: presentedRoot = FixtureBoardTransport.questionResolvedRootID
        case .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded,
            .questionStuckPlanFindings:
            presentedRoot = FixtureBoardTransport.questionStuckPlanRootID
        case .workDetailDocument: presentedRoot = FixtureBoardTransport.documentRootID
        case .workDetailDocumentError: presentedRoot = FixtureBoardTransport.documentErrorRootID
        case .workDetailGuideAbsent: presentedRoot = FixtureBoardTransport.guideAbsentRootID
        default: presentedRoot = nil
        }
        let scrollPosition: CaptureScrollPosition?
        switch scene {
        case .workDetailReadyGuideMiddle: scrollPosition = .middle
        case .questionStuckPlanChoices: scrollPosition = .planChoices
        case .questionStuckPlanExpanded: scrollPosition = .planPassages
        case .questionStuckPlanFindings: scrollPosition = .planFindings
        case .workDetailReadyGuideEnd, .workDetailDetailsGuideEnd: scrollPosition = .end
        case .workDetailManyScreenshots where dynamicTypeSize?.isAccessibilitySize == true:
            scrollPosition = .screenshots
        default: scrollPosition = nil
        }
        self.flags = SimulatorCaptureFlags(
            presentLargeMessage: scene == .chatLargeMessageOpen,
            presentQRScanner: scene == .qrScanner,
            presentSessionSheet: [.sessionSheet, .sessionUnpair, .sessionUnavailable].contains(scene),
            presentUnpairConfirmation: scene == .sessionUnpair,
            presentMergeConfirmation: [
                .workDetailMergeConfirmation, .workDetailPlanConfirmation,
            ].contains(scene),
            presentBackgroundAgentsSheet: [.chatAgentsList, .chatAgentsOutsideWindow, .chatAgentsPartialWindow, .chatAgentsLimitedRoster].contains(scene),
            expandedAgentSessionIDs: scene == .chatAgentsExpanded ? ["sess-ci", "sess-nested"] : [],
            triggerMergeSubmission: [.workDetailMergeSending, .workDetailMergeRefused, .workDetailMergeConnectionLost].contains(scene),
            presentAnswerConfirmation: scene == .questionConfirmation,
            triggerAnswerSubmission: [.questionSending, .questionFailed, .questionConnectionLost].contains(scene),
            answerCapturePhase: {
                switch scene {
                case .questionAlreadyAnswered: return .alreadyAnswered(recorded: nil)
                case .questionNoLongerOpen: return .noLongerOpen
                case .questionSending: return .sending
                case .questionFailed: return .failed("That answer is not valid for this question.")
                case .questionConnectionLost: return .connectionLost
                default: return nil
                }
            }(),
            perItemComplete: scene == .questionPerItemComplete,
            expandPlanPassages: [.questionStuckPlanExpanded, .questionStuckPlanFindings].contains(scene),
            initialScrollPosition: scrollPosition,
            presentScreenshotViewer: scene == .workDetailScreenshotViewer,
            scrollScreenshots: scene == .workDetailFullSizeScroll,
            selectedTab: tab,
            colorScheme: appearance,
            dynamicTypeSize: dynamicTypeSize,
            presentWorkItemRootID: presentedRoot
        )
    }

    static func parse(_ arguments: [String]) -> SimulatorCapture? {
        guard let name = flagValue("--capture-scene", in: arguments) else { return nil }
        guard let scene = Scene(rawValue: name) else {
            fatalError("unknown --capture-scene \(name)")
        }
        let appearance: ColorScheme?
        switch flagValue("--capture-appearance", in: arguments) {
        case nil: appearance = nil
        case "light": appearance = .light
        case "dark": appearance = .dark
        case let other?:
            fatalError("unknown --capture-appearance \(other)")
        }
        let dynamicTypeSize: DynamicTypeSize?
        switch flagValue("--capture-dynamic-type", in: arguments) {
        case nil: dynamicTypeSize = nil
        case "accessibility3": dynamicTypeSize = .accessibility3
        case "xxxLarge": dynamicTypeSize = .xxxLarge
        case let other?:
            fatalError("unknown --capture-dynamic-type \(other)")
        }
        let capture = SimulatorCapture(scene: scene, appearance: appearance, dynamicTypeSize: dynamicTypeSize)
        capture.flags.chatTaskReference = flagValue("--capture-chat-task", in: arguments)
        return capture
    }

    func makeModel() -> AppModel {
        let store = MemoryCredentialsStore()
        if needsSavedPairing {
            store.value = Self.fixtureCredentials
        }
        if scene == .pairingLoadFailed {
            store.loadError = .keychain(-25308)
        }
        let boardCapabilities: [String]
        switch scene {
        case .workDetailReadyNoMergeCapability, .mergingUnavailable:
            boardCapabilities = [
                BoardCapabilities.reviewGuide,
                BoardCapabilities.ownerQuestions,
                BoardCapabilities.workItemScreenshots,
            ]
        case .reviewNoCapability:
            boardCapabilities = [
                BoardCapabilities.reviewGuide,
                BoardCapabilities.mergeWhenReady,
                BoardCapabilities.workItemScreenshots,
                BoardCapabilities.workItemDocument,
            ]
        case .questionAnsweringOff:
            boardCapabilities = [
                BoardCapabilities.reviewGuide,
                BoardCapabilities.mergeWhenReady,
                BoardCapabilities.ownerQuestions,
                BoardCapabilities.workItemScreenshots,
            ]
        default:
            boardCapabilities = [
                BoardCapabilities.reviewGuide,
                BoardCapabilities.mergeWhenReady,
                BoardCapabilities.ownerQuestions,
                BoardCapabilities.answerOwnerQuestions,
                BoardCapabilities.workItemScreenshots,
                BoardCapabilities.workItemDocument,
            ]
        }
        let mergeBehavior: FixtureBoardTransport.MergeBehavior
        switch scene {
        case .workDetailMergeSending: mergeBehavior = .hold
        case .workDetailMergeRefused: mergeBehavior = .refused
        case .workDetailMergeConnectionLost: mergeBehavior = .connectionLost
        default: mergeBehavior = .unimplemented
        }
        let answerBehavior: FixtureBoardTransport.AnswerBehavior
        if !boardCapabilities.contains(BoardCapabilities.answerOwnerQuestions) {
            answerBehavior = .unimplemented
        } else {
            switch scene {
            case .questionSending: answerBehavior = .hold
            case .questionFailed: answerBehavior = .refused
            case .questionConnectionLost: answerBehavior = .connectionLost
            case .questionAlreadyAnswered: answerBehavior = .alreadyAnswered
            case .questionNoLongerOpen: answerBehavior = .noLongerOpen
            default: answerBehavior = .accepted
            }
        }
        let screenshotMode: FixtureScreenshotMode
        switch scene {
        case .workDetailOneScreenshot: screenshotMode = .one
        case .workDetailManyScreenshots, .workDetailScreenshotViewer: screenshotMode = .many
        case .workDetailScreenshotPair: screenshotMode = .pair
        case .workDetailScreenshotLoading: screenshotMode = .loading
        case .workDetailScreenshotFailed: screenshotMode = .failed
        case .workDetailScreenshotImageLoading: screenshotMode = .imageLoading
        case .workDetailScreenshotImageFailed: screenshotMode = .imageFailed
        case .workDetailScreenshotRemoved: screenshotMode = .removed
        case .workDetailFullSizeScroll: screenshotMode = .scrolling
        default: screenshotMode = .none
        }
        return AppModel(
            store: store,
            identity: ClientIdentity(platform: "ios", version: "0.0.0-dev-unstamped"),
            deviceName: "Office iPhone",
            clipboard: { self.clipboard },
            redeem: redeemHandler,
            runWatch: needsWatch,
            watch: needsWatch ? watch : nil,
            chatTransport: chatTransport,
            boardTransport: FixtureBoardTransport(
                capabilities: boardCapabilities,
                mergeBehavior: mergeBehavior,
                answerBehavior: answerBehavior,
                screenshotMode: screenshotMode,
                scene: scene,
                changesHeadAfterLoad: scene == .workDetailHeadChanged
            ),
            productSelectionStore: MemoryProductSelectionStore()
        )
    }

    private var chatTransport: FixtureChatTransport {
        switch scene {
        case .chatLargeMessages, .chatLargeMessageOpen:
            FixtureChatTransport(phase: .idle, largeMessages: true)
        case .chatKeyboardSend:
            FixtureChatTransport(
                phase: .idle, largeMessages: true, longReplies: true, respondsToSend: true)
        case .chatScrollStress:
            FixtureChatTransport(
                phase: .idle, largeMessages: true, longReplies: true, historyPages: 3)
        case .chatWorking:
            FixtureChatTransport(phase: .working)
        case .chatStopping:
            FixtureChatTransport(phase: .working, stopBehavior: .hold)
        case .chatStopFailed:
            FixtureChatTransport(
                phase: .working,
                stopBehavior: .fail(RPCError(code: .unavailable, message: "Lost the connection to Studio.")))
        case .chatAgentsNone:
            FixtureChatTransport(phase: .idle, agentFixture: .noneRunning)
        case .chatAgentsOne:
            FixtureChatTransport(phase: .working, agentFixture: .single)
        case .chatAgentsOutsideWindow:
            FixtureChatTransport(phase: .working, agentFixture: .outsideWindow)
        case .chatAgentsPartialWindow:
            FixtureChatTransport(phase: .working, agentFixture: .partialWindow)
        case .chatAgentsLimitedRoster:
            FixtureChatTransport(phase: .working, agentFixture: .limitedRoster)
        case .chatAgentsSeveral, .chatAgentsExpanded, .chatAgentsList:
            FixtureChatTransport(phase: .working, agentFixture: .several)
        default:
            FixtureChatTransport()
        }
    }

    /// Completes async fixture work after `start()` (paste, wait for banner).
    func finishSetup(_ model: AppModel) async {
        #if targetEnvironment(simulator)
        if scene == .chatKeyboardSend, let chat = model.chat {
            chat.draft = "Continue from the long brief."
            Task { await ChatKeyboardSendProbe.run(chat: chat) }
        } else if ProcessInfo.processInfo.arguments.contains("--capture-scroll-probe") {
            Task { await ChatScrollProbe.run(chat: model.chat) }
        }
        #endif
        if scene == .pairingExpired {
            await model.pastePairingLink()
            return
        }
        if scene == .chatAttachments, let chat = model.chat {
            // One image that can be sent and one over the size the engine takes.
            await chat.addAttachment(FixtureChatTransport.png(width: 900, height: 1600))
            await chat.addAttachment(FixtureChatTransport.png(width: 8001, height: 40))
            chat.draft = "Is this the right spacing?"
        }
        if [
            .chatCleared, .chatWorking, .chatStopping, .chatStopFailed,
            .chatAgentsNone, .chatAgentsOne, .chatAgentsSeveral, .chatAgentsExpanded, .chatAgentsList,
            .chatAgentsOutsideWindow, .chatAgentsPartialWindow, .chatAgentsLimitedRoster,
        ].contains(scene), let chat = model.chat {
            chat.activate()
            let chatDeadline = ContinuousClock.now + .seconds(2)
            while chat.store.status != .live, ContinuousClock.now < chatDeadline {
                try? await Task.sleep(for: .milliseconds(20))
            }
            if scene == .chatCleared {
                await chat.refreshClearSupport()
                await chat.clearChat()?.value
            } else if scene == .chatStopping {
                chat.stopTurn()
            } else if scene == .chatStopFailed {
                await chat.stopTurn()?.value
            }
        }
        guard needsWatch else { return }
        let deadline = ContinuousClock.now + .seconds(2)
        while ContinuousClock.now < deadline {
            if bannerReady(model) { break }
            try? await Task.sleep(for: .milliseconds(20))
        }
        if Self.isWorkDetailScene(scene) {
            let cardsDeadline = ContinuousClock.now + .seconds(2)
            while ContinuousClock.now < cardsDeadline {
                if let board = model.board,
                    !board.readyCards.isEmpty || !board.needsAttentionCards.isEmpty
                {
                    break
                }
                try? await Task.sleep(for: .milliseconds(20))
            }
            let waitMs = switch scene {
            case .workDetailMergeConfirmation, .questionConfirmation: 700
            case .questionSending, .questionFailed, .questionConnectionLost: 600
            case .questionResolved: 1200
            default: 400
            }
            try? await Task.sleep(for: .milliseconds(waitMs))
        }
    }

    private static func isWorkDetailScene(_ scene: Scene) -> Bool {
        switch scene {
        case .workDetailReadyGuide, .workDetailReadyGuideMiddle, .workDetailReadyGuideEnd, .workDetailDetailsGuideEnd,
            .workDetailReadyNoMergeCapability, .workDetailOutdatedGuide, .workDetailNoGuide,
            .workDetailMergeConfirmation, .workDetailMergeSending, .workDetailMergeRefused,
            .workDetailMergeConnectionLost, .workDetailMergeInProgress,
            .workDetailMergeBlocked, .workDetailMergeDroppedOut,
            .workDetailQuestionDismissed, .workDetailQuestionOpen,
            .workDetailNoScreenshots, .workDetailOneScreenshot,
            .workDetailManyScreenshots, .workDetailScreenshotPair,
            .workDetailScreenshotViewer, .workDetailScreenshotLoading,
            .workDetailScreenshotFailed, .workDetailScreenshotImageLoading,
            .workDetailScreenshotImageFailed, .workDetailScreenshotRemoved,
            .workDetailFullSizeScroll,
            .questionYesNo, .questionYesNoWait, .questionMultipleChoice, .questionPerItemChoice,
            .questionPerItemComplete, .questionCreatePrereq, .questionLinkPrereq, .questionPreparing,
            .questionResolved, .questionConfirmation, .questionSending, .questionFailed,
            .questionConnectionLost, .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff,
            .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded, .questionStuckPlanFindings,
            .workDetailDocument, .workDetailDocumentError, .workDetailGuideAbsent, .workDetailHeadChanged,
            .workDetailPlanDecisions, .workDetailPlanSizeOnly, .workDetailPlanConfirmation,
            .workDetailPlanStale, .workDetailPlanMergeRequested:
            true
        default:
            false
        }
    }

    private var needsSavedPairing: Bool {
        switch scene {
        case .pairingLoadFailed, .tabsChat, .tabsInProgress, .tabsReady,
            .reviewBothSections, .reviewReadyOnly, .reviewQuestionsOnly, .reviewEmpty, .reviewNoCapability,
            .questionYesNo, .questionYesNoWait, .questionMultipleChoice, .questionPerItemChoice,
            .questionPerItemComplete, .questionCreatePrereq, .questionLinkPrereq, .questionPreparing,
            .questionResolved, .questionConfirmation, .questionSending, .questionFailed,
            .questionConnectionLost, .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff,
            .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded, .questionStuckPlanFindings,
            .tabsMerging, .mergingSingle, .mergingEmpty, .mergingUnavailable, .chatAttachments, .chatCleared,
            .chatWorking, .chatStopping, .chatStopFailed, .chatAgentsNone, .chatAgentsOne,
            .chatAgentsSeveral, .chatAgentsExpanded, .chatAgentsList,
            .chatAgentsOutsideWindow, .chatAgentsPartialWindow, .chatAgentsLimitedRoster, .chatLargeMessages, .chatLargeMessageOpen,
            .chatKeyboardSend, .chatScrollStress, .bannerConnecting, .bannerLive, .bannerUnavailable, .sessionSheet, .sessionUnpair,
            .sessionUnavailable, .workDetailReadyGuide, .workDetailReadyGuideMiddle, .workDetailReadyGuideEnd, .workDetailDetailsGuideEnd,
            .workDetailReadyNoMergeCapability, .workDetailOutdatedGuide, .workDetailNoGuide,
            .workDetailMergeConfirmation, .workDetailMergeSending, .workDetailMergeRefused,
            .workDetailMergeConnectionLost, .workDetailMergeInProgress,
            .workDetailMergeBlocked, .workDetailMergeDroppedOut,
            .workDetailQuestionDismissed, .workDetailQuestionOpen,
            .workDetailNoScreenshots, .workDetailOneScreenshot,
            .workDetailManyScreenshots, .workDetailScreenshotPair,
            .workDetailScreenshotViewer, .workDetailScreenshotLoading,
            .workDetailScreenshotFailed, .workDetailScreenshotImageLoading,
            .workDetailScreenshotImageFailed, .workDetailScreenshotRemoved,
            .workDetailFullSizeScroll,
            .workDetailDocument, .workDetailDocumentError, .workDetailGuideAbsent, .workDetailHeadChanged,
            .workDetailPlanDecisions, .workDetailPlanSizeOnly, .workDetailPlanConfirmation,
            .workDetailPlanStale, .workDetailPlanMergeRequested:
            true
        case .pairingFresh, .pairingExpired, .qrScanner:
            false
        }
    }

    private var needsWatch: Bool {
        switch scene {
        case .tabsChat, .tabsInProgress, .tabsReady,
            .reviewBothSections, .reviewReadyOnly, .reviewQuestionsOnly, .reviewEmpty, .reviewNoCapability,
            .questionYesNo, .questionYesNoWait, .questionMultipleChoice, .questionPerItemChoice,
            .questionPerItemComplete, .questionCreatePrereq, .questionLinkPrereq, .questionPreparing,
            .questionResolved, .questionConfirmation, .questionSending, .questionFailed,
            .questionConnectionLost, .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff,
            .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded, .questionStuckPlanFindings,
            .tabsMerging, .mergingSingle, .mergingEmpty, .mergingUnavailable, .chatAttachments, .chatCleared,
            .chatWorking, .chatStopping, .chatStopFailed, .chatAgentsNone, .chatAgentsOne,
            .chatAgentsSeveral, .chatAgentsExpanded, .chatAgentsList,
            .chatAgentsOutsideWindow, .chatAgentsPartialWindow, .chatAgentsLimitedRoster, .chatLargeMessages, .chatLargeMessageOpen,
            .chatKeyboardSend, .chatScrollStress, .bannerConnecting, .bannerLive, .bannerUnavailable, .sessionSheet, .sessionUnpair,
            .sessionUnavailable, .workDetailReadyGuide, .workDetailReadyGuideMiddle, .workDetailReadyGuideEnd, .workDetailDetailsGuideEnd,
            .workDetailReadyNoMergeCapability, .workDetailOutdatedGuide, .workDetailNoGuide,
            .workDetailMergeConfirmation, .workDetailMergeSending, .workDetailMergeRefused,
            .workDetailMergeConnectionLost, .workDetailMergeInProgress,
            .workDetailMergeBlocked, .workDetailMergeDroppedOut,
            .workDetailQuestionDismissed, .workDetailQuestionOpen,
            .workDetailNoScreenshots, .workDetailOneScreenshot,
            .workDetailManyScreenshots, .workDetailScreenshotPair,
            .workDetailScreenshotViewer, .workDetailScreenshotLoading,
            .workDetailScreenshotFailed, .workDetailScreenshotImageLoading,
            .workDetailScreenshotImageFailed, .workDetailScreenshotRemoved,
            .workDetailFullSizeScroll,
            .workDetailDocument, .workDetailDocumentError, .workDetailGuideAbsent, .workDetailHeadChanged,
            .workDetailPlanDecisions, .workDetailPlanSizeOnly, .workDetailPlanConfirmation,
            .workDetailPlanStale, .workDetailPlanMergeRequested:
            true
        case .pairingFresh, .pairingExpired, .pairingLoadFailed, .qrScanner:
            false
        }
    }

    private var clipboard: String? {
        scene == .pairingExpired ? Self.fixturePairingLink : nil
    }

    private var redeemHandler: AppModel.RedeemHandler {
        { _, _, _ in
            throw RPCError(
                code: .unauthenticated,
                message: "pairing token is invalid or no longer active")
        }
    }

    private var watch: StreamStore<EngineStatusProjection>.Subscribe {
        switch scene {
        case .bannerConnecting:
            return { _, _ in try await Task.sleep(for: .seconds(3600)) }
        case .bannerUnavailable, .sessionUnavailable:
            return { _, _ in
                throw RPCError(
                    code: .internalError,
                    message: "Lost the connection to Studio.")
            }
        default:
            return { _, deliver in
                var status = Boss_Client_V1_EngineStatus()
                status.health = .healthy
                status.engineVersion = "0.0.0-dev"
                status.products = FixtureBoardTransport.fixtureProducts
                _ = await deliver(status)
                try await Task.sleep(for: .seconds(3600))
            }
        }
    }

    private func bannerReady(_ model: AppModel) -> Bool {
        switch scene {
        case .bannerConnecting:
            model.connectionStatus == .connecting
        case .bannerUnavailable, .sessionUnavailable:
            if case .failed = model.connectionStatus { true } else { false }
        case .tabsChat, .tabsInProgress, .tabsReady,
            .reviewBothSections, .reviewReadyOnly, .reviewQuestionsOnly, .reviewEmpty, .reviewNoCapability,
            .questionYesNo, .questionYesNoWait, .questionMultipleChoice, .questionPerItemChoice,
            .questionPerItemComplete, .questionCreatePrereq, .questionLinkPrereq, .questionPreparing,
            .questionResolved, .questionConfirmation, .questionSending, .questionFailed,
            .questionConnectionLost, .questionAlreadyAnswered, .questionNoLongerOpen, .questionAnsweringOff,
            .questionStuckPlan, .questionStuckPlanChoices, .questionStuckPlanExpanded, .questionStuckPlanFindings,
            .tabsMerging, .mergingSingle, .mergingEmpty, .mergingUnavailable, .chatAttachments, .chatCleared,
            .chatWorking, .chatStopping, .chatStopFailed, .chatAgentsNone, .chatAgentsOne,
            .chatAgentsSeveral, .chatAgentsExpanded, .chatAgentsList,
            .chatAgentsOutsideWindow, .chatAgentsPartialWindow, .chatAgentsLimitedRoster, .chatLargeMessages, .chatLargeMessageOpen,
            .chatKeyboardSend, .chatScrollStress, .bannerLive, .sessionSheet, .sessionUnpair,
            .workDetailReadyGuide, .workDetailReadyGuideMiddle, .workDetailReadyGuideEnd, .workDetailDetailsGuideEnd,
            .workDetailReadyNoMergeCapability, .workDetailOutdatedGuide, .workDetailNoGuide,
            .workDetailMergeConfirmation, .workDetailMergeSending, .workDetailMergeRefused,
            .workDetailMergeConnectionLost, .workDetailMergeInProgress,
            .workDetailMergeBlocked, .workDetailMergeDroppedOut,
            .workDetailQuestionDismissed, .workDetailQuestionOpen,
            .workDetailNoScreenshots, .workDetailOneScreenshot,
            .workDetailManyScreenshots, .workDetailScreenshotPair,
            .workDetailScreenshotViewer, .workDetailScreenshotLoading,
            .workDetailScreenshotFailed, .workDetailScreenshotImageLoading,
            .workDetailScreenshotImageFailed, .workDetailScreenshotRemoved,
            .workDetailFullSizeScroll,
            .workDetailDocument, .workDetailDocumentError, .workDetailGuideAbsent, .workDetailHeadChanged,
            .workDetailPlanDecisions, .workDetailPlanSizeOnly, .workDetailPlanConfirmation,
            .workDetailPlanStale, .workDetailPlanMergeRequested:
            model.connectionStatus == .live
        default:
            true
        }
    }

    static let fixturePairingLink =
        "boss-pair://v1?endpoint=100.64.0.7:9443&invite=\(String(repeating: "A", count: 43))&name=Studio"

    static var fixtureCredentials: EngineCredentials {
        EngineCredentials(
            endpoint: EngineEndpoint("100.64.0.7:9443")!,
            caCertificateDER: nil,
            deviceID: "device-1",
            bearerToken: "fixture-not-a-live-session",
            engineName: "Studio")
    }
}

private func flagValue(_ name: String, in arguments: [String]) -> String? {
    var index = arguments.startIndex
    while index < arguments.endIndex {
        let argument = arguments[index]
        if argument == name {
            let next = arguments.index(after: index)
            guard next < arguments.endIndex else { return nil }
            return arguments[next]
        }
        let prefix = "\(name)="
        if argument.hasPrefix(prefix) {
            return String(argument.dropFirst(prefix.count))
        }
        index = arguments.index(after: index)
    }
    return nil
}

private final class MemoryCredentialsStore: CredentialsStore, Sendable {
    private let stored = Mutex<EngineCredentials?>(nil)
    private let error = Mutex<CredentialsStoreError?>(nil)

    var value: EngineCredentials? {
        get { stored.withLock { $0 } }
        set { stored.withLock { $0 = newValue } }
    }

    var loadError: CredentialsStoreError? {
        get { error.withLock { $0 } }
        set { error.withLock { $0 = newValue } }
    }

    func load() throws -> EngineCredentials? {
        if let error = error.withLock({ $0 }) { throw error }
        return stored.withLock { $0 }
    }

    func save(_ credentials: EngineCredentials) throws {
        stored.withLock { $0 = credentials }
    }

    func delete() throws { stored.withLock { $0 = nil } }
}

@MainActor
private final class MemoryProductSelectionStore: ProductSelectionStore {
    private var productID: String?

    func load() -> String? { productID }

    func save(_ productID: String) {
        self.productID = productID
    }
}
#endif
