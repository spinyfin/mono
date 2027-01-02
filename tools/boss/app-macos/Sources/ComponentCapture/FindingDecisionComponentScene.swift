import SwiftUI

/// Both decision surfaces with representative engine-composed evidence and captions.
@MainActor
enum FindingDecisionComponentScene {
    static let scene = ComponentCaptureScene(
        name: "finding-decisions",
        summary: "Review decisions: source evidence, tracking reasons, and finished follow-ups",
        defaultSize: CGSize(width: 1200, height: 1600),
        states: [
            "before-inline", "after-inline", "before-expanded", "after-expanded",
            "wire-fixture", "left-out-one", "left-out-two", "left-out-several", "left-out-drop", "left-out-old-labels",
        ],
        makeView: { context in
            if context.state == "wire-fixture", let path = context.fixtureFile {
                let data = try Data(contentsOf: URL(fileURLWithPath: path))
                let wire = try JSONSerialization.jsonObject(with: data)
                guard let question = OperatorQuestion.parse(wire) else {
                    throw NSError(domain: "FindingDecisionCapture", code: 1, userInfo: [NSLocalizedDescriptionKey: "Invalid question fixture"])
                }
                return questionView(OperatorQuestionPresentation(question: question, answerInFlight: false, errorMessage: nil), size: context.size)
            }
            if let state = context.state, state.hasPrefix("left-out-") {
                return leftOutView(state: state, size: context.size)
            }
            let before = context.state?.hasPrefix("before") == true
            let expanded = context.state?.hasSuffix("expanded") == true
            return AnyView(HStack(alignment: .top, spacing: 24) {
                ForEach([1, 2], id: \.self) { count in
                    VStack(alignment: .leading, spacing: 12) {
                        Text(count == 1 ? "Single finding" : "Multiple findings").font(.title2.bold())
                        let question = question(count: count, before: before)
                        if expanded {
                            OperatorQuestionFullView(
                                question: question, detailsExpanded: true, originalExpanded: true
                            )
                        } else {
                            WorkBoardCardOperatorQuestion(slice: .init(presentation: question))
                        }
                    }.frame(width: 560)
                }
            }
            .padding(24)
            .frame(width: context.size.width, height: context.size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor)))
        }
    )

    static func question(count: Int, before: Bool) -> OperatorQuestionPresentation {
        var question = BossOperatorQuestionCapture.findingDecisionQuestion(count: count, before: false)
        for index in question.choiceItems.indices {
            question.choiceItems[index].evidence = before ? nil
                : "See candidate_tasks.rs:150 and src/task_status_audit.rs:40; the guard is kept at foo.rs:12. Reference: [internal record reference omitted]."
            question.choiceItems[index].scopeDeferral = ScopeDeferralStatus(
                claimedTracking: true,
                confirmEffect: before
                    ? "Accept files nothing new; the deferral already recorded is not active: \"Compatibility coverage\" is no longer tracked."
                    : "Accept files nothing new; previously recorded work: \"Compatibility coverage\" is already done, \"Production calibration\" already has a pull request open.",
                rejectEffect: "Choosing \"Fix in this PR\" resumes the revision to fix the finding in this PR.",
                records: index == 0 ? [] : [ScopeDeferralRecord(
                    id: "gap_ab12_cd34", workItemID: "task_ab12_cd34",
                    summary: "Production calibration", status: "blocked gap (access), open",
                    reason: before ? "Access is recorded in gap_ab12_cd34; see candidate_tasks.rs:150."
                        : "Access is recorded in [internal record reference omitted]; see candidate_tasks.rs:150."
                )]
            )
        }
        return question
    }

    /// One left-out-work card on both surfaces: the board card and the full question.
    static func leftOutView(state: String, size: CGSize) -> AnyView {
        questionView(leftOutQuestion(state: state), size: size)
    }

    static func questionView(_ question: OperatorQuestionPresentation, size: CGSize) -> AnyView {
        return AnyView(HStack(alignment: .top, spacing: 24) {
            WorkBoardCardOperatorQuestion(slice: .init(presentation: question)).frame(width: 420)
            OperatorQuestionFullView(question: question, detailsExpanded: false, originalExpanded: false)
                .frame(width: 640)
        }
        .padding(24)
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .background(Color(nsColor: .windowBackgroundColor)))
    }

    static func leftOutQuestion(state: String) -> OperatorQuestionPresentation {
        if state == "left-out-old-labels" { return storedTwoChoiceQuestion() }
        let file = "Leave out and file follow-up"
        let drop = "Leave out and drop it"
        let fix = "Fix in this PR"
        let waits = "It waits for this PR to merge, then starts on its own."
        let dropped = "Drops this work and records your decision. Nothing is filed."
        let resumed = "Resumes work on this PR to do it here. No follow-up is filed."
        func item(_ id: String, _ label: String, _ severity: String, _ recommendation: String,
                  _ recommended: String, _ effects: [String]) -> OperatorChoiceItem {
            OperatorChoiceItem(
                id: id, label: label, severity: severity, recommendation: recommendation,
                recommendedChoice: recommended,
                scopeDeferral: ScopeDeferralStatus(confirmEffect: effects[0], choiceEffects: effects)
            )
        }
        let exporters = item(
            "C1", "The report exporters still use the old parser", "medium", "Proposed: file a follow-up.", file,
            ["Files \"Move the report exporters to the new parser\" now. \(waits)", dropped, resumed])
        let snapshot = item(
            "C2", "The production calibration snapshot is missing", "high", "Proposed: file a follow-up.", file,
            [
                "Files 2 follow-ups now: \"Capture the calibration snapshot\", then \"Check builds against the "
                    + "snapshot\". The first waits for this PR to merge; each later one waits for the one before it.",
                dropped, resumed,
            ])
        let helper = item(
            "C3", "The legacy helper was not renamed", "low",
            "Proposed: drop it — Nothing outside the parser calls the helper.", drop,
            ["Files \"Rename the legacy helper\" now. \(waits)", dropped, resumed])
        let items: [OperatorChoiceItem]
        switch state {
        case "left-out-several": items = [exporters, snapshot, helper]
        case "left-out-two": items = [exporters, snapshot]
        case "left-out-drop": items = [helper]
        default: items = [exporters]
        }
        let single = items.count == 1
        return leftOutPresentation(
            items: items, choices: [file, drop, fix],
            bulkLabels: single ? [] : ["File all", "Drop all", "Fix all"],
            explanation: single
                ? "Pick what happens to the item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does."
                : "Pick what happens to each item this PR leaves out: file a follow-up, drop it, or fix it in this PR. Each choice says what it does.")
    }

    /// A card stored before left-out work offered three choices.
    static func storedTwoChoiceQuestion() -> OperatorQuestionPresentation {
        let accept = "Accept: leave out of this PR"
        let saved = "Saved for consideration in \"Deferred: Migrate the report exporters\". Choosing \"Accept\" keeps these records; this saved work is not a scheduled task."
        let fix = "Choosing \"Fix in this PR\" removes this PR's deferral and resumes the revision. Saved work shared with another PR stays available to that PR."
        let item = OperatorChoiceItem(
            id: "C1", label: "The report exporters still use the old parser", severity: "medium",
            recommendation: "Accept: this is separate from the parser change.", recommendedChoice: accept,
            scopeDeferral: ScopeDeferralStatus(claimedTracking: true, confirmEffect: saved, rejectEffect: fix))
        return leftOutPresentation(
            items: [item], choices: [accept, "Fix in this PR"], bulkLabels: ["Accept all", "Fix all"],
            explanation: "The revision proposes leaving the listed review findings out of this PR. Accepting a finding leaves it to a follow-up that starts once this PR merges; requiring a fix archives that follow-up and resumes this revision with only those findings in scope.")
    }

    private static func leftOutPresentation(
        items: [OperatorChoiceItem], choices: [String], bulkLabels: [String], explanation: String
    ) -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(
            questionID: "left-out-work",
            text: items.count == 1 ? "Ship #4315 without this finding?" : "Ship #4315 without these findings?",
            explanation: explanation,
            askedAt: "2026-12-06T12:00:00Z", answerInFlight: false, errorMessage: nil,
            choices: choices, choiceItems: items,
            bulkLabels: bulkLabels,
            subject: BossOperatorQuestionCapture.scopeDispositionTwoFindingQuestion().subject
        )
    }
}
