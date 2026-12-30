#if os(macOS)
import AppKit
import BossClientProtocol
import SwiftUI
import XCTest

@testable import BossIOS

/// Headless captures of the real question answer controls from Simulator
/// capture fixtures. Skipped in ordinary CI; set `BOSS_CAPTURE=1` to write
/// PNGs into `TEST_UNDECLARED_OUTPUTS_DIR`.
@MainActor
final class OwnerQuestionCaptureTests: XCTestCase {
    func testWriteAnswerControlScreenshots() throws {
        guard ProcessInfo.processInfo.environment["BOSS_CAPTURE"] == "1" else {
            throw XCTSkip("set BOSS_CAPTURE=1 to write owner-question screenshots")
        }
        _ = NSApplication.shared
        let root = ProcessInfo.processInfo.environment["TEST_UNDECLARED_OUTPUTS_DIR"].flatMap {
            $0.isEmpty ? nil : $0
        } ?? NSTemporaryDirectory()
        let directory = URL(fileURLWithPath: root, isDirectory: true)
            .appendingPathComponent("owner-question-captures", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        let scenes: [(SimulatorCapture.Scene, String, CGFloat)] = [
            (.questionYesNo, "question-yes-no", 900),
            (.questionYesNoWait, "question-yes-no-wait", 900),
            (.questionMultipleChoice, "question-multiple-choice", 980),
            (.questionPerItemChoice, "question-per-item-incomplete", 1200),
            (.questionPerItemComplete, "question-per-item-complete", 1200),
            (.questionCreatePrereq, "question-create-prereq", 980),
            (.questionLinkPrereq, "question-link-prereq", 900),
            (.questionPreparing, "question-preparing", 820),
            (.questionConfirmation, "question-confirmation", 900),
            (.questionSending, "question-sending", 820),
            (.questionFailed, "question-failed", 820),
            (.questionConnectionLost, "question-connection-lost", 820),
            (.questionAlreadyAnswered, "question-already-answered", 820),
            (.questionNoLongerOpen, "question-no-longer-open", 820),
            (.questionAnsweringOff, "question-answering-off", 820),
        ]
        for (scene, stem, height) in scenes {
            try render(scene: scene, stem: stem, height: height, directory: directory, largeText: false)
        }
        try render(
            scene: .questionYesNo,
            stem: "question-yes-no-large-text",
            height: 900,
            directory: directory,
            largeText: true
        )
        print("owner-question captures wrote to \(directory.path)")
    }

    private func render(
        scene: SimulatorCapture.Scene,
        stem: String,
        height: CGFloat,
        directory: URL,
        largeText: Bool
    ) throws {
        let capture = SimulatorCapture(
            scene: scene,
            dynamicTypeSize: largeText ? .accessibility3 : nil
        )
        let rootID = try XCTUnwrap(capture.flags.presentWorkItemRootID, "root for \(scene.rawValue)")
        let questions = FixtureBoardTransport.fullQuestions(for: rootID)
        XCTAssertFalse(questions.isEmpty, "fixture questions for \(scene.rawValue)")
        let transport = FixtureBoardTransport(
            capabilities: scene == .questionAnsweringOff
                ? [BoardCapabilities.reviewGuide, BoardCapabilities.ownerQuestions]
                : [
                    BoardCapabilities.reviewGuide,
                    BoardCapabilities.ownerQuestions,
                    BoardCapabilities.answerOwnerQuestions,
                ],
            answerBehavior: .accepted,
            scene: scene
        )
        let board = WorkBoardViewModel(selectionStore: MemoryProductSelectionStore(), transport: transport)
        let controller = AnswerOwnerQuestionController(rootID: rootID, board: board)
        controller.applyCapability(scene != .questionAnsweringOff)
        if capture.flags.perItemComplete, let question = questions.first {
            controller.applyCaptureSelections(
                questionID: question.questionID,
                complete: true,
                items: question.choiceItems,
                choices: question.choices
            )
        }
        if let phase = capture.flags.answerCapturePhase, let question = questions.first {
            controller.applyCapturePhase(phase, questionID: question.questionID)
        }
        if capture.flags.presentAnswerConfirmation,
            let question = questions.first,
            let choice = question.answerChoices.first(where: \.needsConfirmation)
        {
            controller.choose(question, label: choice.label)
        }
        let appearances: [(NSAppearance.Name, String, ColorScheme)] = [
            (.aqua, "light", .light),
            (.darkAqua, "dark", .dark),
        ]
        for (appearanceName, appearanceStem, colorScheme) in appearances {
            let host = CaptureHost(
                questions: questions,
                controller: controller,
                colorScheme: colorScheme,
                dynamicTypeSize: largeText ? .accessibility3 : .large,
                showConfirmationChrome: capture.flags.presentAnswerConfirmation
            )
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 390, height: height),
                styleMask: [.titled, .resizable],
                backing: .buffered,
                defer: false
            )
            window.isReleasedWhenClosed = false
            let hosting = NSHostingView(rootView: host)
            hosting.frame = NSRect(x: 0, y: 0, width: 390, height: height)
            window.contentView = hosting
            XCTAssertFalse(window.isVisible, "capture window must never be presented")
            let appearance = try XCTUnwrap(NSAppearance(named: appearanceName))
            hosting.appearance = appearance
            window.appearance = appearance
            hosting.layoutSubtreeIfNeeded()
            let bounds = hosting.bounds
            let bitmap = try XCTUnwrap(
                hosting.bitmapImageRepForCachingDisplay(in: bounds),
                "bitmap for \(stem)-\(appearanceStem)"
            )
            hosting.cacheDisplay(in: bounds, to: bitmap)
            let png = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
            XCTAssertGreaterThan(png.count, 60_000, "\(stem)-\(appearanceStem) looks empty/placeholder")
            let url = directory.appendingPathComponent("\(stem)-\(appearanceStem).png")
            try png.write(to: url)
            window.close()
        }
    }
}

private struct CaptureHost: View {
    let questions: [Boss_Client_V1_OwnerQuestion]
    let controller: AnswerOwnerQuestionController
    let colorScheme: ColorScheme
    let dynamicTypeSize: DynamicTypeSize
    let showConfirmationChrome: Bool

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                ForEach(questions, id: \.questionID) { question in
                    OwnerQuestionBlockView(question: question, controller: controller)
                }
            }
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(width: 390, alignment: .topLeading)
        .environment(\.colorScheme, colorScheme)
        .environment(\.dynamicTypeSize, dynamicTypeSize)
        .preferredColorScheme(colorScheme)
        .background(Color(nsColor: .windowBackgroundColor))
        .overlay {
            // System confirmationDialog chrome is not painted in a
            // never-presented window. Same title, effect, and buttons as
            // WorkItemDetailSheet.
            if showConfirmationChrome, let pending = controller.pendingConfirmation {
                ZStack {
                    Color.black.opacity(0.35)
                    VStack(alignment: .leading, spacing: 12) {
                        Text(pending.title)
                            .font(.headline)
                        Text(pending.message)
                            .font(.body)
                            .fixedSize(horizontal: false, vertical: true)
                        HStack {
                            Button("Cancel", role: .cancel) {}
                            Spacer()
                            Button("Confirm") {}
                                .buttonStyle(.borderedProminent)
                        }
                    }
                    .padding(20)
                    .frame(maxWidth: 320)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 14))
                }
            }
        }
    }
}
#endif
