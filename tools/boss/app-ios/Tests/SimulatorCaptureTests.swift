import BossClientKit
import GRPCCore
import SwiftUI
import XCTest

@testable import BossIOS

@MainActor
final class SimulatorCaptureTests: XCTestCase {
    func testTheFixtureConversationReachesTheTimeline() async throws {
        let capture = SimulatorCapture(scene: .tabsChat)
        let model = capture.makeModel()
        model.start()
        let chat = try XCTUnwrap(model.chat)
        chat.activate()
        let deadline = ContinuousClock.now + .seconds(5)
        while chat.store.status != .live, ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(chat.store.status, .live)
        XCTAssertFalse(chat.rows.contains { $0.content == .unsupported })
        XCTAssertTrue(
            chat.rows.contains {
                if case .permission = $0.content { $0.isLive } else { false }
            })
        chat.stop()
    }

    func testParseReadsSceneAndAppearance() {
        let capture = SimulatorCapture.parse([
            "Boss", "--capture-scene", "pairing-expired", "--capture-appearance", "dark",
        ])
        XCTAssertEqual(capture?.scene, .pairingExpired)
        XCTAssertEqual(capture?.flags.colorScheme, .dark)
        XCTAssertNil(SimulatorCapture.parse(["Boss"]))
    }

    func testWorkDetailScenesSelectReadyTabAndPresentTheMatchingCard() {
        let ready = SimulatorCapture(scene: .workDetailReadyGuide)
        XCTAssertEqual(ready.flags.selectedTab, .ready)
        XCTAssertEqual(ready.flags.presentWorkItemRootID, FixtureBoardTransport.readyGuideRootID)

        let outdated = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-outdated-guide", "--capture-appearance", "dark",
        ])
        XCTAssertEqual(outdated?.scene, .workDetailOutdatedGuide)
        XCTAssertEqual(outdated?.flags.colorScheme, .dark)
        XCTAssertEqual(outdated?.flags.presentWorkItemRootID, FixtureBoardTransport.outdatedRootID)

        let large = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-ready-guide", "--capture-dynamic-type", "accessibility3",
        ])
        XCTAssertEqual(large?.flags.dynamicTypeSize, .accessibility3)
        XCTAssertEqual(large?.flags.presentWorkItemRootID, FixtureBoardTransport.readyGuideRootID)

        let none = SimulatorCapture(scene: .workDetailNoGuide)
        XCTAssertEqual(none.flags.presentWorkItemRootID, FixtureBoardTransport.noGuideRootID)

        let document = SimulatorCapture(scene: .workDetailDocument)
        XCTAssertEqual(document.flags.selectedTab, .ready)
        XCTAssertEqual(document.flags.presentWorkItemRootID, FixtureBoardTransport.documentRootID)

        let confirm = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-confirmation",
        ])
        XCTAssertEqual(confirm?.scene, .workDetailMergeConfirmation)
        XCTAssertEqual(confirm?.flags.selectedTab, .ready)
        XCTAssertEqual(confirm?.flags.presentMergeConfirmation, true)
        XCTAssertEqual(confirm?.flags.presentWorkItemRootID, FixtureBoardTransport.readyGuideRootID)

        let inProgress = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-in-progress",
        ])
        XCTAssertEqual(inProgress?.flags.presentWorkItemRootID, FixtureBoardTransport.mergeInProgressRootID)

        let blocked = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-blocked",
        ])
        XCTAssertEqual(blocked?.flags.presentWorkItemRootID, FixtureBoardTransport.mergeBlockedRootID)

        let dropped = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-dropped-out",
        ])
        XCTAssertEqual(dropped?.flags.presentWorkItemRootID, FixtureBoardTransport.mergeDroppedOutRootID)

        XCTAssertEqual(
            SimulatorCapture.parse(["Boss", "--capture-scene", "work-detail-question-dismissed"])?.flags.presentWorkItemRootID,
            FixtureBoardTransport.questionDismissedRootID)
        XCTAssertEqual(
            SimulatorCapture.parse(["Boss", "--capture-scene", "work-detail-question-open"])?.flags.presentWorkItemRootID,
            FixtureBoardTransport.questionOpenMergeRootID)

        let middle = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-ready-guide-middle",
        ])
        XCTAssertEqual(middle?.flags.initialScrollPosition, .middle)
        XCTAssertEqual(middle?.flags.presentWorkItemRootID, FixtureBoardTransport.readyGuideRootID)

        let end = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-ready-guide-end",
        ])
        XCTAssertEqual(end?.flags.initialScrollPosition, .end)
        XCTAssertEqual(end?.flags.presentWorkItemRootID, FixtureBoardTransport.readyGuideRootID)

        let sending = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-sending",
        ])
        XCTAssertEqual(sending?.flags.triggerMergeSubmission, true)

        let refused = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-refused",
        ])
        XCTAssertEqual(refused?.flags.triggerMergeSubmission, true)

        let lost = SimulatorCapture.parse([
            "Boss", "--capture-scene", "work-detail-merge-connection-lost",
        ])
        XCTAssertEqual(lost?.flags.triggerMergeSubmission, true)

        let reviewBoth = SimulatorCapture.parse([
            "Boss", "--capture-scene", "review-both-sections", "--capture-dynamic-type", "accessibility3",
        ])
        XCTAssertEqual(reviewBoth?.flags.selectedTab, .ready)
        XCTAssertEqual(reviewBoth?.flags.dynamicTypeSize, .accessibility3)

        let perItem = SimulatorCapture.parse([
            "Boss", "--capture-scene", "question-per-item-choice", "--capture-appearance", "dark",
        ])
        XCTAssertEqual(perItem?.flags.selectedTab, .ready)
        XCTAssertEqual(perItem?.flags.colorScheme, .dark)
        XCTAssertEqual(perItem?.flags.presentWorkItemRootID, FixtureBoardTransport.questionPerItemChoiceRootID)

        let complete = SimulatorCapture.parse(["Boss", "--capture-scene", "question-per-item-complete"])
        XCTAssertEqual(complete?.flags.perItemComplete, true)
        XCTAssertEqual(complete?.flags.presentWorkItemRootID, FixtureBoardTransport.questionPerItemChoiceRootID)

        let leftOutOne = SimulatorCapture.parse(["Boss", "--capture-scene", "question-left-out-one"])
        XCTAssertEqual(leftOutOne?.flags.selectedTab, .ready)
        XCTAssertEqual(leftOutOne?.flags.presentWorkItemRootID, FixtureBoardTransport.questionLeftOutOneRootID)

        let leftOutTwo = SimulatorCapture.parse([
            "Boss", "--capture-scene", "question-left-out-two", "--capture-appearance", "dark",
        ])
        XCTAssertEqual(leftOutTwo?.flags.selectedTab, .ready)
        XCTAssertEqual(leftOutTwo?.flags.colorScheme, .dark)
        XCTAssertEqual(leftOutTwo?.flags.presentWorkItemRootID, FixtureBoardTransport.questionLeftOutTwoRootID)

        let answerConfirm = SimulatorCapture.parse(["Boss", "--capture-scene", "question-confirmation"])
        XCTAssertEqual(answerConfirm?.flags.presentAnswerConfirmation, true)
        XCTAssertEqual(answerConfirm?.flags.presentWorkItemRootID, FixtureBoardTransport.questionYesNoWaitRootID)

        let answerSending = SimulatorCapture.parse(["Boss", "--capture-scene", "question-sending"])
        XCTAssertEqual(answerSending?.flags.triggerAnswerSubmission, true)
        XCTAssertEqual(answerSending?.flags.answerCapturePhase, .sending)

        let answerFailed = SimulatorCapture.parse(["Boss", "--capture-scene", "question-failed"])
        XCTAssertEqual(answerFailed?.flags.triggerAnswerSubmission, true)
        XCTAssertEqual(
            answerFailed?.flags.answerCapturePhase,
            .failed("That answer is not valid for this question.")
        )

        let answerLost = SimulatorCapture.parse(["Boss", "--capture-scene", "question-connection-lost"])
        XCTAssertEqual(answerLost?.flags.triggerAnswerSubmission, true)
        XCTAssertEqual(answerLost?.flags.answerCapturePhase, .connectionLost)

        let already = SimulatorCapture.parse(["Boss", "--capture-scene", "question-already-answered"])
        XCTAssertEqual(already?.flags.answerCapturePhase, .alreadyAnswered(recorded: nil))

        let closed = SimulatorCapture.parse(["Boss", "--capture-scene", "question-no-longer-open"])
        XCTAssertEqual(closed?.flags.answerCapturePhase, .noLongerOpen)

        let answeringOff = SimulatorCapture.parse(["Boss", "--capture-scene", "question-answering-off"])
        XCTAssertEqual(answeringOff?.flags.presentWorkItemRootID, FixtureBoardTransport.questionYesNoRootID)
    }

    func testQuestionAnsweringOffSceneOmitsAnswerCapabilityAndKeepsQuestions() async {
        let off = SimulatorCapture(scene: .questionAnsweringOff).makeModel()
        off.start()
        let ownerQuestionsOff = await off.board?.hasOwnerQuestionsCapability()
        let answerOff = await off.board?.hasAnswerOwnerQuestionsCapability()
        XCTAssertEqual(ownerQuestionsOff, true)
        XCTAssertEqual(answerOff, false)
        off.unpair()

        let on = SimulatorCapture(scene: .questionYesNo).makeModel()
        on.start()
        let ownerQuestionsOn = await on.board?.hasOwnerQuestionsCapability()
        let answerOn = await on.board?.hasAnswerOwnerQuestionsCapability()
        XCTAssertEqual(ownerQuestionsOn, true)
        XCTAssertEqual(answerOn, true)
        on.unpair()
    }

    func testReviewNoCapabilitySceneOmitsOwnerQuestionsCapability() async {
        let withoutCap = SimulatorCapture(scene: .reviewNoCapability).makeModel()
        withoutCap.start()
        let capableWithout = await withoutCap.board?.hasOwnerQuestionsCapability()
        XCTAssertEqual(capableWithout, false)
        withoutCap.unpair()

        let withCap = SimulatorCapture(scene: .reviewBothSections).makeModel()
        withCap.start()
        let capableWith = await withCap.board?.hasOwnerQuestionsCapability()
        XCTAssertEqual(capableWith, true)
        withCap.unpair()
    }

    func testNoMergeCapabilitySceneOmitsMergeCapabilityFromFixtureTransport() async {
        let withoutCap = SimulatorCapture(scene: .workDetailReadyNoMergeCapability).makeModel()
        withoutCap.start()
        let boardWithout = withoutCap.board
        let capableWithout = await boardWithout?.hasMergeWhenReadyCapability()
        XCTAssertEqual(capableWithout, false)
        withoutCap.unpair()

        let withCap = SimulatorCapture(scene: .workDetailReadyGuide).makeModel()
        withCap.start()
        let boardWith = withCap.board
        let capableWith = await boardWith?.hasMergeWhenReadyCapability()
        XCTAssertEqual(capableWith, true)
        withCap.unpair()
    }

    func testAttachmentSceneLeavesOneSendableAndOneRefusedImage() async throws {
        let capture = SimulatorCapture(scene: .chatAttachments)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        let chat = try XCTUnwrap(model.chat)
        XCTAssertEqual(chat.attachments.count, 2)
        XCTAssertEqual(Array(chat.attachmentProblems.values), ["Larger than 8000 px"])
        XCTAssertFalse(chat.canSend)
    }

    func testChatStopScenesSetUpWorkingStoppingAndFailedStates() async throws {
        let working = SimulatorCapture(scene: .chatWorking).makeModel()
        working.start()
        await SimulatorCapture(scene: .chatWorking).finishSetup(working)
        let workingChat = try XCTUnwrap(working.chat)
        XCTAssertTrue(workingChat.canStopTurn)
        XCTAssertNil(workingChat.stopState)
        workingChat.stop()

        let stopping = SimulatorCapture(scene: .chatStopping).makeModel()
        stopping.start()
        await SimulatorCapture(scene: .chatStopping).finishSetup(stopping)
        let stoppingChat = try XCTUnwrap(stopping.chat)
        XCTAssertEqual(stoppingChat.stopState, .stopping)
        stoppingChat.stop()

        let failed = SimulatorCapture(scene: .chatStopFailed).makeModel()
        failed.start()
        await SimulatorCapture(scene: .chatStopFailed).finishSetup(failed)
        let failedChat = try XCTUnwrap(failed.chat)
        XCTAssertEqual(failedChat.stopState, .failed("Could not reach the engine."))
        failedChat.stop()
    }

    func testPairingFreshShowsTheEmptyForm() async {
        let capture = SimulatorCapture(scene: .pairingFresh)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertFalse(model.loadFailed)
        XCTAssertNil(model.pairingError)
        XCTAssertNil(model.credentials)
    }

    func testExpiredPairingLinkShowsTheInlineError() async {
        let capture = SimulatorCapture(scene: .pairingExpired)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertEqual(
            model.pairingError,
            "This pairing link is invalid or has already been used. Generate a new one with bossctl devices pair.")
    }

    func testLoadFailureKeepsTheSavedPairingAndOffersRetry() async {
        let capture = SimulatorCapture(scene: .pairingLoadFailed)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .pairing)
        XCTAssertTrue(model.loadFailed)
        XCTAssertEqual(
            model.pairingError,
            "Could not load the saved pairing. Unlock this iPhone and retry.")
        XCTAssertNil(model.credentials)
    }

    func testConnectingBannerUsesTheFixtureWatch() async {
        let capture = SimulatorCapture(scene: .bannerConnecting)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.screen, .session)
        XCTAssertEqual(model.banner, .info("Connecting to Studio…"))
        XCTAssertEqual(model.credentials?.engineName, "Studio")
        model.unpair()
    }

    func testLiveBannerIsHiddenWhenTheFixtureEngineIsHealthy() async {
        let capture = SimulatorCapture(scene: .bannerLive)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.connectionStatus, .live)
        XCTAssertEqual(model.banner, .hidden)
        XCTAssertEqual(model.engineStatus?.engineVersion, "0.0.0-dev")
        model.unpair()
    }

    func testUnavailableBannerShowsTheFixtureFailure() async {
        let capture = SimulatorCapture(scene: .bannerUnavailable)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(model.banner, .error("Lost the connection to Studio."))
        model.unpair()
    }

    func testSessionSheetReportsATerminalFailureAsDisconnected() async {
        let capture = SimulatorCapture(scene: .sessionUnavailable)
        let model = capture.makeModel()
        model.start()
        await capture.finishSetup(model)
        XCTAssertEqual(
            DeviceSessionSheet.healthLabel(status: model.connectionStatus, engine: model.engineStatus),
            "Disconnected")
        model.unpair()
    }

    func testSessionSheetNeverReportsConnectingAfterATerminalStatus() {
        XCTAssertEqual(
            DeviceSessionSheet.healthLabel(status: .upgradeRequired(message: "old"), engine: nil),
            "Update required")
        XCTAssertEqual(DeviceSessionSheet.healthLabel(status: .unauthorized, engine: nil), "Unpaired")
        XCTAssertEqual(DeviceSessionSheet.healthLabel(status: .connecting, engine: nil), "Connecting")
    }

    func testCaptureBoardDoesNotWriteTheStandardProductPreference() throws {
        let key = "work.selectedProductID"
        let previous = UserDefaults.standard.object(forKey: key)
        defer {
            if let previous {
                UserDefaults.standard.set(previous, forKey: key)
            } else {
                UserDefaults.standard.removeObject(forKey: key)
            }
        }
        UserDefaults.standard.set("prod-from-defaults", forKey: key)

        let capture = SimulatorCapture(scene: .tabsReady)
        let model = capture.makeModel()
        model.start()
        let board = try XCTUnwrap(model.board)
        board.selectProduct("prod-mono")
        XCTAssertEqual(UserDefaults.standard.string(forKey: key), "prod-from-defaults")
        model.unpair()
    }
}
