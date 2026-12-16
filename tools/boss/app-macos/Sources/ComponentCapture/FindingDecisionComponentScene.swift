import SwiftUI

/// Both decision surfaces with representative engine-composed evidence and captions.
@MainActor
enum FindingDecisionComponentScene {
    static let scene = ComponentCaptureScene(
        name: "finding-decisions",
        summary: "Review decisions: source evidence, tracking reasons, and finished follow-ups",
        defaultSize: CGSize(width: 1200, height: 1600),
        states: ["before-inline", "after-inline", "before-expanded", "after-expanded"],
        makeView: { context in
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
}
