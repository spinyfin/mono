import Foundation

/// The open question a blocked worker asked the user, as projected onto a
/// task by the engine (`Task.operator_question`, `OperatorQuestionView` on the
/// wire). `nil` on `WorkTask` once the question is answered or withdrawn.
///
/// The card renders `text` with labeled decision context from `explanation`;
/// technical details stay in the full-question sheet. `askedAt` orders awaiting-answer
/// cards at the top of the Doing column's Queued section.
struct OperatorQuestion: Hashable {
    /// How the user answers. Mirrors `OperatorAnswerType`. The yes/no and
    /// prerequisite kinds are answered with two buttons (named by
    /// [[optionLabels]] when the engine sent names, Yes / No otherwise), a
    /// multiple-choice question with one button per option; a payload carrying any other kind
    /// is not decoded (see [[parse(_:)]]) because the card has no UI to answer it.
    /// Every kind the engine defines must have a case here and a
    /// [[controls]] renderer; `OperatorQuestionCardRenderTests` reads the
    /// engine's enum and fails for any kind that is missing.
    enum AnswerType: String, Hashable, CaseIterable {
        case yesNo = "yes_no"
        /// Yes proceeds now; No creates a task only a person completes
        /// (named on [[OperatorQuestion.prerequisiteTask]], marked
        /// `confirmedByPerson`) and the work waits for it.
        case yesNoWait = "yes_no_wait"
        /// One button per entry of [[OperatorQuestion.choices]]; the answer is
        /// the chosen string, verbatim.
        case multipleChoice = "multiple_choice"
        /// One picker per entry of [[OperatorQuestion.choiceItems]], each
        /// independently choosing from [[OperatorQuestion.choices]].
        case perItemChoice = "per_item_choice"
        /// The worker proposes a task that must land before it can proceed;
        /// the proposal rides on [[OperatorQuestion.prerequisiteTask]].
        case createPrerequisiteTask = "create_prerequisite_task"
        /// Wait for an existing open task the worker named by id or PR;
        /// the existing task rides on [[OperatorQuestion.prerequisiteTask]].
        case linkPrerequisiteTask = "link_prerequisite_task"

        /// The answer controls the card and full-question sheet draw for this kind.
        enum Controls: Equatable {
            /// Two buttons: Yes / No, or the engine's names for them.
            case twoAnswers
            /// One button per entry of [[OperatorQuestion.choices]].
            case oneButtonPerChoice
            /// One row of choice buttons per entry of [[OperatorQuestion.choiceItems]].
            case choicePerItem
        }

        /// Exhaustive so a new kind cannot compile without a renderer.
        var controls: Controls {
            switch self {
            case .yesNo, .yesNoWait, .createPrerequisiteTask, .linkPrerequisiteTask:
                return .twoAnswers
            case .multipleChoice:
                return .oneButtonPerChoice
            case .perItemChoice:
                return .choicePerItem
            }
        }
    }

    let id: String
    let text: String
    let answerType: AnswerType
    let explanation: String
    /// When the worker's run declared the question, as the engine's epoch-seconds string (`AutomationTime.parse` also accepts RFC 3339).
    let askedAt: String
    /// The run that asked; the answer restarts the task in a new run.
    let executionID: String
    var runSummary: String? = nil
    var isDeclaredIncomplete: Bool { id.hasPrefix("oq_incomplete_") }
    /// The proposed or existing task, present when `answerType` is
    /// `.createPrerequisiteTask` or `.linkPrerequisiteTask`, which the card
    /// shows behind "Details"; or the condition a person confirms when the
    /// answer to a `.yesNoWait` question is No (`confirmedByPerson`), which the card
    /// names on the card and explains in the full question.
    var prerequisiteTask: PrerequisiteTaskProposal? = nil
    /// The options of a `.multipleChoice` or `.perItemChoice` question, in
    /// the engine's order; empty for every other answer type.
    var choices: [String] = []
    /// The entry of `choices` the engine expects typed words for (its `reply`
    /// option); the card draws a text field above that button.
    var replyChoice: String? = nil
    /// Items on a `.perItemChoice` question, each independently choosing one
    /// of `choices`; empty for every other answer type.
    var choiceItems: [OperatorChoiceItem] = []
    /// Optional one-click bulk labels aligned 1:1 with `choices` (for example
    /// `"Accept all"` / `"Fix all"`) on a multi-item `.perItemChoice` card.
    var bulkLabels: [String] = []
    /// What the engine calls the two answers of a prerequisite question whose
    /// answers are distinct actions (Split / Bypass limit). `nil` for a genuine
    /// Yes/No question and for any question stored before options were named,
    /// which keep Yes / No. The card shows exactly what the engine sent.
    var optionLabels: AnswerOptionLabels? = nil
    /// The PR and work item the question is about, when the engine recorded
    /// them. The card renders links from this, never from title text.
    var subject: OperatorQuestionSubject? = nil
    /// Engine-resolved deferral tracking for scope-disposition questions.
    var scopeDeferral: ScopeDeferralStatus? = nil
    var provenance: OperatorQuestionProvenance? = nil
    /// True while the engine is still generating the plain-language explanation.
    /// The original wording stays visible and remains answerable.
    var preparing: Bool = false
    /// Storage question kind (`"worker"`, `"candidate_review"`, `"origin_gap"`),
    /// when projected by the engine's open-question view.
    var questionKind: String? = nil

    /// How many options the engine accepts on a multiple-choice question
    /// (`OperatorAnswerType::MIN_CHOICES` / `MAX_CHOICES`).
    static let choiceCountRange = 2...6

    /// Decode the wire `operator_question` object. Absent / null / malformed
    /// → `nil`, and so is a question whose `answer_type.kind` this build
    /// cannot render: a stored question the card cannot answer would be a
    /// permanent park, so such a task falls back to the plain blocked card
    /// in Backlog (its tooltip already carries the question text via
    /// `blocked_detail`) rather than a Queued card with no buttons.
    static func parse(_ value: Any?) -> OperatorQuestion? {
        guard let dict = value as? [String: Any],
              let id = dict["id"] as? String,
              let text = dict["text"] as? String,
              let answerTypeDict = dict["answer_type"] as? [String: Any],
              let kind = answerTypeDict["kind"] as? String,
              let answerType = AnswerType(rawValue: kind),
              let askedAt = dict["asked_at"] as? String
        else { return nil }
        var prerequisiteTask: PrerequisiteTaskProposal? = nil
        if answerType == .yesNoWait {
            // No creates this step; without its name the card cannot say
            // what No does, so fall back to the plain blocked card.
            guard let name = Self.nonEmpty(answerTypeDict["name"]) else { return nil }
            prerequisiteTask = PrerequisiteTaskProposal(
                name: name,
                brief: (answerTypeDict["brief"] as? String) ?? "",
                confirmedByPerson: true
            )
        }
        if answerType == .createPrerequisiteTask {
            // A proposal with nothing to show behind "Details" cannot be
            // displayed; fall back to the plain blocked card.
            guard let name = answerTypeDict["name"] as? String,
                  let brief = answerTypeDict["brief"] as? String
            else { return nil }
            prerequisiteTask = PrerequisiteTaskProposal(name: name, brief: brief)
        }
        if answerType == .linkPrerequisiteTask {
            guard let name = answerTypeDict["name"] as? String, !name.isEmpty
            else { return nil }
            prerequisiteTask = PrerequisiteTaskProposal(
                name: name,
                brief: "",
                pullRequest: answerTypeDict["pr_url"] as? String,
                existing: true
            )
        }
        var optionLabels: AnswerOptionLabels? = nil
        if answerType == .createPrerequisiteTask {
            optionLabels = AnswerOptionLabels.parse(answerTypeDict["option_labels"])
        }
        var choices: [String] = []
        var replyChoice: String? = nil
        var choiceItems: [OperatorChoiceItem] = []
        var bulkLabels: [String] = []
        if answerType == .multipleChoice || answerType == .perItemChoice {
            // Options the card cannot render as distinct buttons make a
            // question nobody can answer; fall back to the plain blocked card.
            guard let wireChoices = answerTypeDict["choices"] as? [String],
                  choiceCountRange.contains(wireChoices.count),
                  // Compare scalars, as the engine compares bytes: String equality
                  // would merge canonically equivalent spellings the engine
                  // accepts as distinct.
                  Set(wireChoices.map { Array($0.unicodeScalars.map(\.value)) }).count == wireChoices.count,
                  !wireChoices.contains(where: { $0.isEmpty })
            else { return nil }
            choices = wireChoices
            let options = (answerTypeDict["options"] as? [[String: Any]]) ?? []
            replyChoice = options.first { $0["disposition"] as? String == "reply" }
                .flatMap { $0["label"] as? String }
                .flatMap { choices.contains($0) ? $0 : nil }
        }
        if answerType == .perItemChoice {
            guard let wireItems = answerTypeDict["items"] as? [[String: Any]], !wireItems.isEmpty else {
                return nil
            }
            if let wireBulk = answerTypeDict["bulk_labels"] as? [String],
               wireBulk.count == choices.count,
               !wireBulk.contains(where: { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }) {
                bulkLabels = wireBulk
            }
            var parsedItems: [OperatorChoiceItem] = []
            var seenIds = Set<String>()
            for item in wireItems {
                guard let itemId = item["id"] as? String, !itemId.isEmpty,
                      let label = item["label"] as? String, !label.isEmpty,
                      seenIds.insert(itemId).inserted
                else { return nil }
                let recommended = Self.nonEmpty(item["recommended_choice"]).flatMap {
                    choices.contains($0) ? $0 : nil
                }
                parsedItems.append(
                    OperatorChoiceItem(
                        id: itemId,
                        label: label,
                        severity: Self.nonEmpty(item["severity"]),
                        summary: Self.nonEmpty(item["summary"]),
                        file: Self.nonEmpty(item["file"]),
                        detail: Self.nonEmpty(item["detail"]),
                        evidence: Self.nonEmpty(item["evidence"]),
                        recommendation: Self.nonEmpty(item["recommendation"]),
                        recommendedChoice: recommended,
                        sourceURL: Self.nonEmpty(item["source_url"]),
                        sourceLabel: Self.nonEmpty(item["source_label"]),
                        scopeDeferral: ScopeDeferralStatus.parse(item["scope_deferral"])
                    )
                )
            }
            choiceItems = parsedItems
        }
        return OperatorQuestion(
            id: id,
            text: text,
            answerType: answerType,
            explanation: (dict["explanation"] as? String) ?? "",
            askedAt: askedAt,
            executionID: (dict["execution_id"] as? String) ?? "",
            runSummary: dict["run_summary"] as? String,
            prerequisiteTask: prerequisiteTask,
            choices: choices,
            replyChoice: replyChoice,
            choiceItems: choiceItems,
            bulkLabels: bulkLabels,
            optionLabels: optionLabels,
            subject: OperatorQuestionSubject.parse(answerTypeDict["subject"]),
            scopeDeferral: ScopeDeferralStatus.parse(answerTypeDict["scope_deferral"]),
            provenance: OperatorQuestionProvenance.parse(dict["provenance"]),
            preparing: (dict["preparing"] as? Bool) ?? false,
            questionKind: Self.nonEmpty(dict["question_kind"])
        )
    }

    private static func nonEmpty(_ value: Any?) -> String? {
        guard let text = (value as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty
        else { return nil }
        return text
    }
}

/// The PR under review and the work item that owns it (`OperatorQuestionSubject`
/// on the wire). Every part is optional: a card links whichever the engine
/// resolved.
struct OperatorQuestionSubject: Hashable {
    var prNumber: Int? = nil
    var prURL: String? = nil
    var workItemID: String? = nil
    var workItemName: String? = nil

    static func parse(_ value: Any?) -> OperatorQuestionSubject? {
        guard let dict = value as? [String: Any] else { return nil }
        func text(_ key: String) -> String? {
            guard let raw = (dict[key] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty
            else { return nil }
            return raw
        }
        let subject = OperatorQuestionSubject(
            prNumber: (dict["pr_number"] as? NSNumber)?.intValue,
            prURL: text("pr_url"),
            workItemID: text("work_item_id"),
            workItemName: text("work_item_name")
        )
        return subject == OperatorQuestionSubject() ? nil : subject
    }

    /// "PR #12", or "Pull request" when only the URL is known.
    var prLabel: String {
        prNumber.map { "PR #\($0)" } ?? "Pull request"
    }

    /// Open the file at the PR head even when it is outside the changed-file set.
    /// Descriptive labels and unsafe/non-repository paths stay plain text.
    func fileURL(_ path: String) -> URL? {
        let parts = path.split(separator: "/", omittingEmptySubsequences: false)
        guard !path.isEmpty, !path.contains(where: { $0.isWhitespace }),
              !parts.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }),
              path.contains("/") || path.contains("."),
              let prURL, var components = URLComponents(string: prURL),
              components.scheme == "https", components.host != nil else { return nil }
        let prParts = components.path.split(separator: "/")
        guard prParts.count == 4, prParts[2] == "pull", Int(prParts[3]) != nil else { return nil }
        components.path = "/\(prParts[0])/\(prParts[1])/blob/refs/pull/\(prParts[3])/head/" + path
        components.query = nil
        components.fragment = nil
        return components.url
    }
}

/// One selectable item on a `.perItemChoice` card (`OperatorChoiceItem` on the wire).
struct OperatorChoiceItem: Hashable {
    let id: String
    let label: String
    /// Finding severity (e.g. `critical`, `high`, `medium`, `low`). When set,
    /// the card shows the finding id, severity badge, and title.
    var severity: String? = nil
    /// Concise one-line summary of the finding.
    var summary: String? = nil
    /// File the item concerns; rendered as a link when the card has a PR.
    var file: String? = nil
    /// Longer explanation, shown expandable under the label.
    var detail: String? = nil
    /// Worker's checkable evidence, collapsed by default and expandable.
    var evidence: String? = nil
    /// Per-finding recommendation text, or `"No recommendation."`.
    var recommendation: String? = nil
    /// Exact choice string when the engine has a directional recommendation.
    var recommendedChoice: String? = nil
    /// Link to the PR's review comment or review report for this finding.
    var sourceURL: String? = nil
    /// Display text for `sourceURL`.
    var sourceLabel: String? = nil
    var scopeDeferral: ScopeDeferralStatus? = nil
}

/// What the engine calls the two answers of a two-path question
/// (`AnswerOptionLabels` on the wire). The card renders these verbatim.
/// `yes` is the button that answers [[OperatorAnswer.yesNo]]`(true)`, `no` the
/// one that answers `false`; the app attaches no meaning to the words.
struct AnswerOptionLabels: Hashable {
    let yes: String
    let no: String

    static func parse(_ value: Any?) -> AnswerOptionLabels? {
        // Half a pair or indistinguishable names must fall back to Yes / No.
        guard let wire = value as? [String: Any],
              let yes = wire["yes"] as? String, let no = wire["no"] as? String,
              !yes.isEmpty, !no.isEmpty, yes != no else { return nil }
        return AnswerOptionLabels(yes: yes, no: no)
    }
}

/// The task a blocked worker proposes as its prerequisite, or the existing
/// task a link question waits for (`CreatePrerequisiteTask` /
/// `LinkPrerequisiteTask` on the wire).
struct PrerequisiteTaskProposal: Hashable {
    let name: String
    /// The proposed task's self-contained brief. Empty on a link question.
    let brief: String
    /// Bound pull request URL when the existing task owns one.
    var pullRequest: String? = nil
    /// `true` when this is an existing task to wait for, not a proposal to create.
    var existing: Bool = false
    /// `true` for the step a `.yesNoWait` question's No adds: a person
    /// confirms `name` (how is in `brief`) and the asking work waits for it.
    var confirmedByPerson: Bool = false
}

/// The user's answer, shaped by the question's `AnswerType`. Encodes to
/// the wire `OperatorAnswer` tagged object.
enum OperatorAnswer: Equatable {
    case yesNo(Bool)
    /// The chosen option of a multiple-choice question, exactly as offered.
    case multipleChoice(String)
    /// One chosen option per item id on a per-item choice question.
    case perItemChoice([String: String])
    /// The owner's typed words, for a question with a `replyChoice`.
    case text(String)

    var wirePayload: [String: Any] {
        switch self {
        case .yesNo(let value):
            return ["kind": "yes_no", "value": value]
        case .multipleChoice(let value):
            return ["kind": "multiple_choice", "value": value]
        case .perItemChoice(let choices):
            return ["kind": "per_item_choice", "choices": choices]
        case .text(let value):
            return ["kind": "text", "value": value]
        }
    }
}

/// One engine-created follow-up work item linked on a scope-disposition card.
struct ScopeDeferralRecord: Hashable {
    let id: String
    let workItemID: String
    let summary: String
    var displayID: String? = nil
    var status: String? = nil
    var prURL: String? = nil
    var reason: String? = nil

}

/// Engine-verified deferral tracking attached to a scope-disposition question.
struct ScopeDeferralStatus: Hashable {
    var claimedTracking: Bool = false
    var requiredByOriginalBrief: Bool = false
    var givesUp: String = ""
    let confirmEffect: String
    var rejectEffect: String? = nil
    var archivedTaskIDs: [String] = []
    var records: [ScopeDeferralRecord] = []

    static func parse(_ value: Any?) -> ScopeDeferralStatus? {
        guard let dict = value as? [String: Any],
              let confirmEffect = (dict["confirm_effect"] as? String)?
                  .trimmingCharacters(in: .whitespacesAndNewlines),
              !confirmEffect.isEmpty
        else { return nil }
        let rawRecords = (dict["records"] as? [[String: Any]]) ?? []
        let records = rawRecords.compactMap { entry -> ScopeDeferralRecord? in
            guard let id = entry["id"] as? String, !id.isEmpty,
                  let summary = entry["summary"] as? String, !summary.isEmpty
            else { return nil }
            let workItemID = (entry["work_item_id"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? id
            return ScopeDeferralRecord(
                id: id,
                workItemID: workItemID,
                summary: summary,
                displayID: entry["display_id"] as? String,
                status: entry["status"] as? String,
                prURL: entry["pr_url"] as? String,
                reason: entry["reason"] as? String
            )
        }
        return ScopeDeferralStatus(
            claimedTracking: (dict["claimed_tracking"] as? Bool) ?? false,
            requiredByOriginalBrief: (dict["required_by_original_brief"] as? Bool) ?? false,
            givesUp: (dict["gives_up"] as? String) ?? "",
            confirmEffect: confirmEffect,
            rejectEffect: (dict["reject_effect"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
            archivedTaskIDs: (dict["archived_task_ids"] as? [String]) ?? [],
            records: records
        )
    }
}

/// What the card needs to render the inline question, precomputed for
/// [[WorkCardSnapshot]] so the card stays a pure render of its snapshot.
struct OperatorQuestionPresentation: Equatable {
    let questionID: String
    let text: String
    var explanation: String
    let askedAt: String
    /// `true` while an answer for this question is awaiting the engine's
    /// reply; both buttons are disabled so a double click cannot send twice.
    let answerInFlight: Bool
    /// Transient refusal from the last answer attempt (`Conflict`,
    /// `NotFound`, …). The card stays in place until the next
    /// `WorkItemUpdated` moves it; this tells the user why a click did
    /// nothing.
    let errorMessage: String?
    var runSummary: String? = nil
    /// Set for a "create a prerequisite task" question; the full-question
    /// sheet shows the proposed task's name and brief.
    var prerequisiteTask: PrerequisiteTaskProposal? = nil
    /// The options of a multiple-choice or per-item choice question; empty for
    /// a Yes/No question, which keeps its Yes / No buttons.
    var choices: [String] = []
    /// The choice answered by typing, drawn as a text field and a button.
    var replyChoice: String? = nil
    /// Items on a per-item choice question; empty for other question types.
    var choiceItems: [OperatorChoiceItem] = []
    /// Optional one-click bulk labels aligned with `choices` for multi-item cards.
    var bulkLabels: [String] = []
    /// Names for the two buttons of a prerequisite question whose answers are
    /// distinct actions; `nil` keeps Yes / No.
    var optionLabels: AnswerOptionLabels? = nil
    /// PR and work item this question is about, linked from the card header.
    var subject: OperatorQuestionSubject? = nil
    /// Engine-resolved deferral tracking for scope-disposition questions.
    var scopeDeferral: ScopeDeferralStatus? = nil
    var provenance: OperatorQuestionProvenance? = nil
    /// True while a finding-decision explanation is still being generated.
    var preparing: Bool = false

    /// The reason is the recorded completion summary, never inferred from card prose.
    var stoppedReason: String? {
        guard questionID.hasPrefix("oq_incomplete_"), provenance?.forwardedRewrite != true else { return nil }
        guard let reason = runSummary, !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        else { return "The worker gave no reason" }
        return reason
    }

    /// The inline question is capped here; the full-question sheet shows the whole text.
    static let inlineLineLimit = 3

    /// The task a No creates for a person to finish, on a "not yet" question
    /// (`yes_no_wait`). The card names it next to the buttons.
    var personConfirmation: PrerequisiteTaskProposal? {
        guard let task = prerequisiteTask, task.confirmedByPerson else { return nil }
        return task
    }
}

extension OperatorQuestionPresentation {
    /// Shared mapping from the engine's operator-question payload. Callers
    /// keep their own gating (Kanban column vs Navigator family membership).
    init(question: OperatorQuestion, answerInFlight: Bool, errorMessage: String?) {
        self.init(
            questionID: question.id,
            text: question.text,
            explanation: question.explanation,
            askedAt: question.askedAt,
            answerInFlight: answerInFlight,
            errorMessage: errorMessage,
            runSummary: question.runSummary,
            prerequisiteTask: question.prerequisiteTask,
            choices: question.choices,
            replyChoice: question.replyChoice,
            choiceItems: question.choiceItems,
            bulkLabels: question.bulkLabels,
            optionLabels: question.optionLabels,
            subject: question.subject,
            scopeDeferral: question.scopeDeferral,
            provenance: question.provenance,
            preparing: question.preparing
        )
    }
}

/// User-readable text for the engine's typed `OperatorQuestionError`
/// (`{"code": "not_found" | "conflict" | "validation_failed", ...}`).
enum OperatorQuestionFailure {
    static func message(from value: Any?) -> String {
        guard let dict = value as? [String: Any], let code = dict["code"] as? String else {
            return "The engine refused the answer."
        }
        switch code {
        case "not_found":
            return "This question no longer exists."
        case "conflict":
            let state = (dict["state"] as? String) ?? "closed"
            var message = "This question can no longer be answered (it was \(state))."
            if let answer = dict["answer"] as? [String: Any] {
                if let yes = answer["value"] as? Bool {
                    message += " Recorded answer: \(yes ? "Yes" : "No")."
                } else if let choice = answer["value"] as? String {
                    message += " Recorded answer: \(choice)."
                }
            }
            return message
        case "validation_failed":
            let detail = (dict["message"] as? String) ?? "the answer does not fit the question"
            return "The engine rejected the answer: \(detail)"
        default:
            return "The engine refused the answer (\(code))."
        }
    }
}

/// Coordinator audit context; absent on questions created before gatekeeping.
struct OperatorQuestionProvenance: Hashable {
    enum Origin: String, Hashable {
        case rewritten
        case raisedByCoordinator = "raised_by_coordinator"
        case passthroughUnavailable = "passthrough_unavailable"
        case passthroughTimeout = "passthrough_timeout"
        case passthroughLoopCap = "passthrough_loop_cap"
        case passthroughRateLimit = "passthrough_rate_limit"
    }

    struct OriginalQuestion: Hashable {
        let text: String
        let explanation: String
        var runSummary: String? = nil
    }

    let gatekeeperEventID: String
    let origin: Origin
    var decisionSummary: String? = nil
    var originalQuestion: OriginalQuestion? = nil
    var forwardedRewrite = false

    static func parse(_ value: Any?) -> Self? {
        guard let dict = value as? [String: Any],
              let eventID = dict["gatekeeper_event_id"] as? String,
              let rawOrigin = dict["origin"] as? String,
              let origin = Origin(rawValue: rawOrigin) else { return nil }
        var original: OriginalQuestion?
        if let snapshot = dict["original_question"] as? [String: Any],
           let text = snapshot["text"] as? String,
           let explanation = snapshot["explanation"] as? String {
            original = OriginalQuestion(text: text, explanation: explanation, runSummary: snapshot["run_summary"] as? String)
        }
        return Self(gatekeeperEventID: eventID, origin: origin,
                    decisionSummary: dict["decision_summary"] as? String, originalQuestion: original,
                    forwardedRewrite: dict["forwarded_rewrite"] as? Bool ?? false)
    }
}
