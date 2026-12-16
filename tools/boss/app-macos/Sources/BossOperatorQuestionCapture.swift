import AppKit
import SwiftUI

/// Quiet, isolated fixture: --capture-reveal-state=operator-question --capture-to.
@MainActor
enum BossOperatorQuestionCapture {
    private static var window: NSWindow?

    static let scopeChoices = ["In scope: add to a revision", "Out of scope: drop", "Separate work: propose a follow-up"]
    static let scopeExample = """
    What this question is asking:
    PR #4253 changes the order revisions run in when a PR has both a merge-conflict fix and a review-findings fix waiting.
    • Old behaviour: a new conflict fix jumped ahead of an already-waiting review-findings fix, using saved “wait for” links.
    • New behaviour: first come, first served. The PR stops creating those links.

    What the finding wants:
    The reviewer wants to remove links the old code already wrote, so fixes queued before an upgrade also use the new order.

    What the scope increase would be:
    A one-time cleanup on upgrade to remove old links from not-yet-started revisions and restore the normal order, plus an upgrade test. This is a small migration, but it rewrites existing production data.

    What happens if you drop it:
    Only PRs caught mid-queue during upgrade keep the old order. Their conflict fix still runs first, which works. Once it finishes, the link no longer holds anything back. New revisions use the new order. The difference is temporary, heals itself, and nothing gets stuck.

    Recommendation:
    Out of scope: drop
    A short-lived ordering difference for a handful of PRs does not justify a migration that rewrites live data.

    Details:
    The old prioritize_conflict_revision function persisted dependency edges and changed executions to waiting_dependency; an existing linked conflict revision returns StillLive.
    """

    static let confirmationChoices = ["Leave the code as it is", "Make the requested changes in this PR"]
    static let confirmationExample = """
    What this question is asking:
    A revision left review findings out of this PR and needs the owner to confirm or overturn that.

    What the finding wants:
    The reviewer wants those findings fixed on this PR, not deferred.

    What the scope increase would be:
    Resume the revision and land the rejected findings here.

    What happens if you drop it:
    The recorded rejections stand and the PR can proceed.

    Recommendation:
    Leave the code as it is
    The evidence justifies leaving those findings out of this PR.

    Details:
    Original evidence: old links expire when the conflict fix finishes.
    """

    static func scopeExampleQuestion(after: Bool) -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(
            questionID: after ? "scope-after" : "scope-before",
            text: "A review finding goes beyond what PR #4253 set out to do. What should happen to it?",
            explanation: "Add it to a revision of this PR, drop it, or propose it as separate work.",
            askedAt: "2026-12-04T12:00:00Z", answerInFlight: false, errorMessage: nil,
            choices: scopeChoices,
            choiceItems: [OperatorChoiceItem(
                id: "old-links", label: after ? "Clean up the old revision order?" : "Priority-bump edges already persisted by the old code are not reconciled on upgrade",
                file: after ? nil : "tools/boss/engine/work-db/src/revision_helpers.rs",
                detail: after ? scopeExample : "The new FIFO rule applies only at revision creation. The removed prioritize_conflict_revision persisted blocks edges from older queued findings revisions to the newer conflict revision and demoted their executions to waiting_dependency. Nothing in this PR repairs those edges, and an existing live linked conflict revision makes conflict detection return StillLive without absorption."
            )]
        )
    }

    static func scopeDispositionTwoFindingQuestion() -> OperatorQuestionPresentation {
        let choices = ["Accept: leave out of this PR", "Fix in this PR"]
        return OperatorQuestionPresentation(
            questionID: "scope-disposition-two-findings",
            text: "Decide whether to leave 2 review findings out of this PR?",
            explanation: "The revision proposes leaving the listed review findings out of this PR. Accepting a finding records it as deferred scope with the worker's evidence; requiring a fix resumes this revision with only the rejected findings in scope.",
            askedAt: "2026-12-06T12:00:00Z",
            answerInFlight: false,
            errorMessage: nil,
            choices: choices,
            choiceItems: [
                OperatorChoiceItem(
                    id: "C2",
                    label: "Full-stack gaps (coordinator RPC routing, dispatcher/ACP turn, real-turn usage) described only in prose, no engine deferral",
                    severity: "high",
                    summary: "Integration tests skip coordinator RPC routing and real ACP turn execution; wire tests or record an engine deferral.",
                    file: "tools/boss/engine/core/src/coordinator.rs",
                    evidence: "Coordinator RPC routing harness is partial at tools/boss/engine/core/src/coordinator.rs:42; gaps were described in prose in the PR body.",
                    recommendation: "Automatable in this PR.",
                    recommendedChoice: choices[1],
                    sourceURL: "https://github.com/spinyfin/mono/pull/4315",
                    sourceLabel: "PR #4315 review"
                ),
                OperatorChoiceItem(
                    id: "C3",
                    label: "Production calibration snapshot not performed and not recorded as an engine deferral",
                    severity: "high",
                    summary: "Production calibration snapshot requires live production database metrics that cannot be run in this sandbox.",
                    file: "tools/boss/docs/calibration.md",
                    evidence: "Sandbox has no production DB access; snapshot must be run against production after merge.",
                    recommendation: "Worker cannot do this: requires production data.",
                    recommendedChoice: choices[0],
                    sourceURL: "https://github.com/spinyfin/mono/pull/4315#discussion_r987654",
                    sourceLabel: "Review comment"
                ),
            ],
            bulkLabels: ["Accept all", "Fix all"],
            subject: OperatorQuestionSubject(
                prNumber: 4315,
                prURL: "https://github.com/spinyfin/mono/pull/4315",
                workItemID: "rev_4315",
                workItemName: "PR #4315 review findings"
            )
        )
    }

    static func confirmationExampleQuestion(after: Bool) -> OperatorQuestionPresentation {
        OperatorQuestionPresentation(
            questionID: after ? "confirm-after" : "confirm-before",
            text: after ? "Accept leaving old queue links alone?" : "Ship #42 without this finding?",
            explanation: after ? confirmationExample : """
            Context:
            The revision proposes leaving review findings out of this PR. Check the finding and evidence before deciding.
            Leave it out of this PR: allow the PR to proceed without the test.
            Do it in this PR now: resume the revision to fix these findings in this PR.
            Recommendation:
            Confirm if the evidence justifies the scope; reject if the finding must be fixed here.
            Details:
            - C2 [medium] Missing empty-input coverage (scope_disposition, round 1)
              Finding: Add a test for the empty-input branch in src/parser.rs.
              Evidence: The parser changes are handled separately in mono#4200, src/parser.rs:42.
            """,
            askedAt: "2026-12-03T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "Decide whether the empty-input test belongs in this PR.",
            choices: after ? confirmationChoices : ["Leave it out of this PR", "Do it in this PR now"]
        )
    }

    static func start(path: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        if CommandLine.arguments.contains("--capture-finding-decisions") {
            startFindingDecisions(path: path)
            return
        }
        var question = OperatorQuestionPresentation(
            questionID: "capture-question",
            text: "Only resend actions that definitely never left the app?",
            explanation: """
            Context:
            The app sometimes loses edits or board moves when its connection drops. Resending every failed message could make an action happen twice because the app cannot tell which messages arrived.
            Yes:
            Resend only messages that never left; show others as “may not have gone through” for you to check. Smaller change; avoids double actions.
            No:
            Keep work blocked until duplicate detection is authorized, so all failed messages can be resent safely. Bigger change.
            Recommendation:
            I recommend Yes because a double action is worse than asking you to check.
            Details:
            NWConnection contentProcessed does not acknowledge remote delivery.
            https://developer.apple.com/videos/play/wwdc2018/715/
            """,
            askedAt: "2026-10-14T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "Connection recovery needs a delivery decision."
        )
        let legacyChoiceQuestion = OperatorQuestionPresentation(
            questionID: "capture-scope-question",
            text: "Ship #42 without this finding?",
            explanation: """
            Context:
            The revision proposes leaving review findings out of this PR. Check the finding and evidence before deciding.
            Leave it out of this PR: allow the PR to proceed without the test.
            Do it in this PR now: resume the revision to fix these findings in this PR.
            Recommendation:
            Confirm if the evidence justifies the scope; reject if the finding must be fixed here.
            Details:
            - C2 [medium] Missing empty-input coverage (scope_disposition, round 1)
              Finding: Add a test for the empty-input branch in src/parser.rs.
              Evidence: The parser changes are handled separately in mono#4200, src/parser.rs:42.
            """,
            askedAt: "2026-12-03T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "Decide whether the empty-input test belongs in this PR.",
            choices: ["Leave it out of this PR", "Do it in this PR now"]
        )
        // A split-vs-bypass question as it was asked before the engine named its
        // options: stored without option names, so it keeps Yes / No.
        let legacySplit = OperatorQuestionPresentation(
            questionID: "capture-split-legacy",
            text: "Split this 75-file change (limit 30) by landing 'Untangle the worker-launch code from the rest of the engine' first, or keep it in one PR?",
            explanation: """
            Context:
            The change touches 75 files and the repository allows 30 per PR.
            Yes:
            Land the worker-launch cleanup as its own PR first, then finish the rest on top of it.
            No:
            Keep everything in one PR under a one-time file-count exception.
            Recommendation:
            I recommend No because the change only makes sense as one unit.
            """,
            askedAt: "2026-10-14T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "The change is over the file-count limit."
        )
        // The same question with the options the engine now names.
        let namedSplit = OperatorQuestionPresentation(
            questionID: "capture-split-named",
            text: "Split this 75-file change (limit 30) by landing 'Untangle the worker-launch code from the rest of the engine' first, or bypass the limit and keep it in one PR?",
            explanation: """
            Context:
            The change touches 75 files and the repository allows 30 per PR.
            Split:
            Land the worker-launch cleanup as its own PR first, then finish the rest on top of it.
            Bypass limit:
            Keep everything in one PR under a one-time file-count exception.
            Recommendation:
            I recommend Bypass limit because the change only makes sense as one unit.
            """,
            askedAt: "2026-10-14T12:00:00Z", answerInFlight: false, errorMessage: nil,
            runSummary: "The change is over the file-count limit.",
            optionLabels: AnswerOptionLabels(yes: "Split", no: "Bypass limit")
        )
        question.provenance = OperatorQuestionProvenance(
            gatekeeperEventID: "capture-rewrite", origin: .rewritten,
            decisionSummary: "Resending delivered actions needs a human decision.",
            originalQuestion: .init(text: "Authorize replay of ambiguous deliveries?",
                                    explanation: "Delivery acknowledgements do not prove receipt.",
                                    runSummary: "Investigated connection recovery.")
        )
        var choiceQuestion = OperatorQuestionPresentation(
            questionID: "capture-rewritten-choice", text: legacyChoiceQuestion.text,
            explanation: """
            Context:
            One review finding needs an empty-input test. Choose whether it belongs in this PR.
            Leave it out of this PR:
            Allow the PR to proceed with the test handled separately.
            Do it in this PR now:
            Resume work to add the test before this PR proceeds.
            Recommendation:
            Fix the test here unless the separate parser change already covers it.
            Details:
            src/parser.rs:42 needs empty-input coverage.
            """,
            askedAt: legacyChoiceQuestion.askedAt, answerInFlight: false, errorMessage: nil,
            choices: legacyChoiceQuestion.choices
        )
        choiceQuestion.provenance = OperatorQuestionProvenance(
            gatekeeperEventID: "capture-choice", origin: .rewritten,
            decisionSummary: "The review scope needs confirmation.",
            originalQuestion: .init(text: "Ship this PR without the empty-input test?", explanation: "The parser test is separate.")
        )
        let raised = OperatorQuestionPresentation(
            questionID: "capture-unrun-chore", text: "Has the build-host token been renewed?",
            explanation: "Context:\nBuilds cannot authenticate until the host token is renewed.\nYes:\nMark the prerequisite complete and resume waiting changes.\nNo:\nKeep the prerequisite open until the token is renewed.\nRecommendation:\nConfirm after renewing the token.",
            askedAt: "2026-12-03T12:00:00Z", answerInFlight: false, errorMessage: nil,
            provenance: OperatorQuestionProvenance(
                gatekeeperEventID: "capture-raised", origin: .raisedByCoordinator,
                decisionSummary: "An expired build-host token blocks several changes."
            )
        )
        var passthrough = legacySplit
        passthrough.provenance = OperatorQuestionProvenance(gatekeeperEventID: "capture-timeout", origin: .passthroughTimeout)
        let view = VStack(alignment: .leading, spacing: 28) {
            HStack(alignment: .top, spacing: 32) {
                VStack(alignment: .leading) {
                    CollapsibleWorkBoardSection(
                        sectionID: "doing-needs-attention", title: "Needs Attention",
                        count: 5, defaultExpanded: true, countLabel: "5 decisions waiting"
                    ) {
                        WorkBoardCardOperatorQuestion(slice: .init(presentation: question))
                        WorkBoardCardOperatorQuestion(slice: .init(presentation: choiceQuestion))
                        WorkBoardCardOperatorQuestion(slice: .init(presentation: passthrough))
                        WorkBoardCardOperatorQuestion(slice: .init(presentation: namedSplit))
                        WorkBoardCardOperatorQuestion(slice: .init(presentation: raised))
                    }
                }.frame(width: 300)
                VStack(alignment: .leading) {
                    Text("Full question sheet — details collapsed").font(.headline)
                    OperatorQuestionFullView(question: question)
                }
                VStack(alignment: .leading) {
                    Text("Full question sheet — details expanded").font(.headline)
                    OperatorQuestionFullView(question: choiceQuestion, detailsExpanded: true, originalExpanded: true)
                }
            }
            HStack(alignment: .top, spacing: 32) {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Before — PR #4253").font(.title2.bold())
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: scopeExampleQuestion(after: false)))
                    Text("Technical wording behind Details").font(.headline).padding(.top)
                    Text(scopeExampleQuestion(after: false).choiceItems[0].detail ?? "")
                        .font(.callout).foregroundStyle(.secondary)
                }.frame(width: 460)
                VStack(alignment: .leading, spacing: 12) {
                    Text("After — PR #4253").font(.title2.bold())
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: scopeExampleQuestion(after: true)))
                    Text("Confirmation after").font(.title2.bold()).padding(.top)
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: confirmationExampleQuestion(after: true)))
                    Text("Scope disposition (2 findings)").font(.title2.bold()).padding(.top)
                    WorkBoardCardOperatorQuestion(slice: .init(presentation: scopeDispositionTwoFindingQuestion()))
                }.frame(width: 460)
            }
        }
        .padding(24)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1560, height: 2400),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("question capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    /// Focused single- and multi-finding evidence, rendered by the real card.
    /// Use --capture-finding-decisions with the operator-question capture mode.
    /// The before flag supplies legacy wording; reproduce the old layout using
    /// the pre-change card and item-view sources as well.
    private static func startFindingDecisions(path: String) {
        let before = CommandLine.arguments.contains("--capture-finding-decisions-before")
        let full = CommandLine.arguments.contains("--capture-finding-decisions-full")
        let view = HStack(alignment: .top, spacing: 24) {
            ForEach([1, 2], id: \.self) { count in
                VStack(alignment: .leading, spacing: 12) {
                    Text(count == 1 ? "Single finding" : "Multiple findings").font(.title2.bold())
                    let question = findingDecisionQuestion(count: count, before: before)
                    if full {
                        OperatorQuestionFullView(question: question, detailsExpanded: true, originalExpanded: true)
                    } else {
                        WorkBoardCardOperatorQuestion(slice: .init(presentation: question))
                    }
                }
                .frame(width: full ? 540 : 340)
            }
        }
        .padding(24)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: full ? 1152 : 752, height: 1800),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Review finding decisions — \(before ? "before" : "after")"
        captureWindow.appearance = NSAppearance(named: .aqua)
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("finding decision capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func findingDecisionQuestion(count: Int, before: Bool) -> OperatorQuestionPresentation {
        let choices = ["Accept: leave out of this PR", "Fix in this PR"]
        let items = Array([
            OperatorChoiceItem(id: "C2", label: "Missing empty-input coverage", severity: "medium"),
            OperatorChoiceItem(id: "C3", label: "Production calibration snapshot missing", severity: "high"),
        ].prefix(count))
        let titles = items.map(\.label).joined(separator: "; ")
        var question = OperatorQuestionPresentation(
            questionID: "finding-decisions",
            text: before ? "Ship #4315 without this work: \(titles)?"
                : (count == 1 ? "Ship #4315 without this finding?" : "Ship #4315 without these findings?"),
            explanation: "Choose whether to leave each finding out or fix it in this PR.",
            askedAt: "2026-12-06T12:00:00Z", answerInFlight: false, errorMessage: nil,
            choices: choices, choiceItems: items,
            bulkLabels: ["Accept all", "Fix all"],
            subject: scopeDispositionTwoFindingQuestion().subject
        )
        let inactive = CommandLine.arguments.contains("--capture-finding-decisions-inactive")
        let untracked = CommandLine.arguments.contains("--capture-finding-decisions-untracked")
        let title = "Deferred: Complete the remaining geometry, data analysis, and probability procedures with independent compatibility coverage"
        let shortTitle = String(title.prefix(80)) + "…"
        let recordList = before ? "cand_capture_geometry (\"\(shortTitle)\", candidate, unreviewed)" : "\"\(shortTitle)\""
        for index in question.choiceItems.indices {
            let record = ScopeDeferralRecord(
                id: "cand_capture_geometry", workItemID: "task_capture_revision", summary: title,
                status: "candidate, unreviewed", prURL: "https://github.com/spinyfin/mono/pull/5083",
                reason: "Keep the parser change focused while preserving the remaining compatibility work for review."
            )
            question.choiceItems[index].evidence = before ? "Recorded scope_disposition citing cand_capture_geometry in exec_capture_revision." : nil
            let confirm: String
            if inactive {
                confirm = before
                    ? "Accept files nothing new; the deferral already recorded is not active: \(title) (candidate, rejected)."
                    : "Accept files nothing new; the deferral already recorded is not active: \"\(title)\" is no longer tracked."
            } else if untracked {
                confirm = "Choosing \"Accept\" drops this work; nothing will be filed."
            } else {
                confirm = "Tracked in \(recordList). Choosing \"Accept\" leaves it tracked\(before ? " with the status shown above" : "")."
            }
            question.choiceItems[index].scopeDeferral = ScopeDeferralStatus(
                claimedTracking: true,
                confirmEffect: confirm,
                rejectEffect: inactive || untracked
                    ? "Choosing \"Fix in this PR\" resumes the revision to fix the finding in this PR."
                    : "Choosing \"Fix in this PR\" archives \(recordList) with the reason recorded and resumes the revision to fix the finding in this PR.",
                records: inactive || untracked ? [] : [record]
            )
        }
        question.explanation = "Context:\nThe revision proposes leaving the listed review findings out of this PR.\nRecommendation:\nChoose whether to leave the work tracked or fix it in this PR.\nDetails:\nC2 [medium] Missing empty-input coverage (\(before ? "scope_disposition" : "proposed deferral"), round 1)."
        if before { question.explanation += "\nEvidence: Recorded cand_capture_geometry in exec_capture_revision." }

        return question
    }

    /// Quiet, isolated fixture for `--capture-reveal-state=major-deferred-scope --capture-to`:
    /// renders the exact 3-choice owner question emitted by `deferred_scope_owner_gate`
    /// in both the inline card (`WorkBoardCardOperatorQuestion`) and the full sheet
    /// (`OperatorQuestionFullView`).
    static func startMajorDeferredScope(path: String) {
        let choices = [
            "Do the rest in this PR",
            "Ship this and file the rest as a follow-up",
            "Accept the reduced scope permanently",
        ]
        let countsQuestion = OperatorQuestionPresentation(
            questionID: "major-deferred-scope-counts",
            text: "This work asked for 102, shipped 5, and deferred 97. How should we proceed?",
            explanation: """
            Context:
            What was asked: 102. What shipped: 5. What is deferred: 97 (97 of 102 comparison slots remain unfilled).

            Worker's reason: batch size limit

            The worker also noted that the original requirement or target was revised or reduced.
            Do the rest in this PR:
            Resumes work on this pull request to finish the remaining scope under the same checks and limits.
            Ship this and file the rest as a follow-up:
            Keeps what shipped and files the deferred remainder as a follow-up item.
            Accept the reduced scope permanently:
            Keeps what shipped and accepts the reduced scope with no follow-up.
            Recommendation:
            Decide whether to finish the remaining scope in this pull request, split it into a follow-up, or accept the reduced scope permanently.
            """,
            askedAt: "2026-12-12T22:00:00Z",
            answerInFlight: false,
            errorMessage: nil,
            choices: choices
        )
        let revisedQuestion = OperatorQuestionPresentation(
            questionID: "major-deferred-scope-revised",
            text: "The worker revised or reduced the deliverable requirement instead of completing it as asked. How should we proceed?",
            explanation: """
            Context:
            What is deferred: remaining comparison slots

            Worker's reason: revises the two-per-skill coverage requirement

            The worker stated that the requirement or target itself was revised or reduced, which is a scope change for you to decide rather than an automatic follow-up.
            Do the rest in this PR:
            Resumes work on this pull request to finish the remaining scope under the same checks and limits.
            Ship this and file the rest as a follow-up:
            Keeps what shipped and files the deferred remainder as a follow-up item.
            Accept the reduced scope permanently:
            Keeps what shipped and accepts the reduced scope with no follow-up.
            Recommendation:
            Decide whether to finish the remaining scope in this pull request, split it into a follow-up, or accept the reduced scope permanently.
            """,
            askedAt: "2026-12-12T22:05:00Z",
            answerInFlight: false,
            errorMessage: nil,
            choices: choices
        )
        let view = HStack(alignment: .top, spacing: 28) {
            VStack(alignment: .leading, spacing: 16) {
                Text("Inline board cards").font(.headline)
                WorkBoardCardOperatorQuestion(slice: .init(presentation: countsQuestion))
                WorkBoardCardOperatorQuestion(slice: .init(presentation: revisedQuestion))
            }
            .frame(width: 340)
            VStack(alignment: .leading, spacing: 20) {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Full question sheet (97 of 102 deferred)").font(.headline)
                    OperatorQuestionFullView(question: countsQuestion)
                }
                VStack(alignment: .leading, spacing: 12) {
                    Text("Full question sheet (requirement revised)").font(.headline)
                    OperatorQuestionFullView(question: revisedQuestion)
                }
            }
            .frame(width: 520)
        }
        .padding(24)
        let captureWindow = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 960, height: 1480),
            styleMask: [.titled], backing: .buffered, defer: false
        )
        captureWindow.title = "Major deferred scope — owner decision"
        captureWindow.appearance = NSAppearance(named: .aqua)
        captureWindow.contentView = NSHostingView(rootView: view)
        window = captureWindow
        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("major deferred scope capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }
}
