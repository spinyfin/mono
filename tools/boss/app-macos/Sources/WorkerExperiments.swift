import Foundation

/// The token-experiment arms the engine recorded for one run, as the
/// worker details show them. Mirrors the engine's `ExecutionExperiments`
/// (live-state `experiments` field). Everything here was recorded when the
/// run launched; the app never draws an arm or reads a feature flag.
struct WorkerExperiments: Hashable {
    /// Whether the treatment reached the launch, as recorded at launch.
    struct Outcome: Hashable {
        let applied: Bool
        let reason: String?
    }

    /// The arm for each experiment key (`treatment`, `control`, `stopped`,
    /// `not_applicable`, `unsplit`, `not_eligible`). `nil` means no arm set was recorded for the run.
    let arms: [String: String]?
    /// Launch outcomes by key. Empty when no launch evidence was recorded.
    let outcomes: [String: Outcome]
    /// Whether any launch evidence was recorded at all.
    let hasLaunchRecord: Bool
    /// The run's PR family: how each experiment counts for the cost report.
    let family: [String: FamilyEntry]
    /// Enrolment status for experiment keys absent from `family` (e.g. `"not_recorded"`).
    let familyUnlistedStatus: String?

    struct FamilyEntry: Hashable {
        let status: String
        let countedArm: String?
    }

    static let notRecorded = WorkerExperiments(
        arms: nil,
        outcomes: [:],
        hasLaunchRecord: false,
        family: [:],
        familyUnlistedStatus: nil
    )

    /// Plain-language name of an experiment key. Unknown keys read as their
    /// key with spaces, so a new experiment is shown without an app release.
    static func label(forKey key: String) -> String {
        switch key {
        case "terse_worker_output": return "terse output"
        case "terse_worker_output_instructions": return "terse output instructions"
        case "delta_rereview": return "delta re-review"
        case "batched_search": return "batched search"
        case "blocking_waits": return "blocking waits"
        case "ci_as_build": return "CI as build"
        case "ci_fix_detailed_brief": return "detailed CI-fix brief"
        case "ci_fix_standard_tier": return "CI-fix standard tier"
        case "ci_fix_standard_tier_v2": return "CI-fix standard tier v2"
        case "claude_lean_environment_v2": return "lean environment"
        case "codex_review_sol": return "Codex review"
        case "investigation_routing": return "investigation routing"
        case "min_review_changed_lines": return "minimum review size"
        case "min_review_changed_lines_v2": return "minimum review interdiff (20 lines)"
        case "post_merge_review_slim": return "slim post-merge review"
        case "post_merge_review_sonnet": return "Sonnet post-merge review"
        case "review_guide_when_ready": return "review guide when ready"
        case "revision_gate_bar": return "revision gate bar"
        case "supervisor_standard_tier": return "supervisor standard tier"
        case "worker_autocompact": return "worker autocompact"
        default: return key.replacingOccurrences(of: "_", with: " ")
        }
    }

    /// A recorded not-applied reason in plain words.
    ///
    /// Mirrors the engine's emitted `TreatmentApplication::NotApplied` reason
    /// codes in `tools/boss/engine/execution-runner/src/runner/`
    /// (`worker_spawn/application.rs`, `worker_spawn.rs`,
    /// `worker_spawn/codex_review_sol.rs`, `prompt.rs`, `prompt/tool_use.rs`,
    /// `pane_spawn.rs`) and `tools/boss/engine/effort/src/lib.rs`, and the
    /// matching Rust table in `tools/boss/bossctl/src/agents_experiments.rs`.
    static func reasonText(_ reason: String?) -> String {
        switch reason {
        case "review_role": return "only applies to a specific review role; this run is not one"
        case "supervisor_role": return "does not apply to the review supervisor role"
        case "review_phase": return "does not apply to this review phase"
        case "review_round": return "only applies to subsequent review rounds"
        case "review_profile": return "does not apply to this review profile"
        case "worker_kind": return "this worker kind does not take it"
        case "repository": return "this repository does not take it"
        case "driver": return "this driver does not take it"
        case "driver_not_applicable": return "experiment does not apply to this driver"
        case "not_no_evidence_ci_fix": return "only applies to no-evidence CI-fix revisions"
        case "not_evidence_ci_fix": return "only applies to Standard CI-fix revisions"
        case "queue_ci_verification": return "does not apply to merge-queue CI verification"
        case "failure_detail_unavailable": return "CI failure detail was unavailable"
        case "not_review_finding_revision": return "only applies to pre-merge review-finding revisions"
        case "missing_review_verdict": return "no pre-merge review verdict was recorded for this revision"
        case "missing_reviewed_sha": return "review verdict had no reviewed commit SHA"
        case "missing_review_findings": return "no review findings were extracted for this revision"
        case "untrusted_review_evidence": return "stored review verdict evidence failed validation"
        case "not_treated": return "not in the treatment arm"
        case "ci_fix": return "does not apply to CI-fix revisions"
        case "model_precedence": return "overridden by a higher-precedence model pin or pool tier"
        case "effort_unchanged": return "routed model and effort already match the default"
        case "effort_at_floor": return "effort is already at or below the small floor"
        case "not_evaluated": return "not evaluated during spawn resolution"
        case "not_a_launch_phase_treatment": return "not decided at launch"
        case "no_launch_treatment": return "no launch-time change for this experiment"
        case "launch_experiments_unconfigured": return "launch experiments are not configured on this launcher"
        case "remote_launch_options_unsupported": return "remote launcher cannot apply it"
        case "retired_adopted_unconditionally": return "experiment retired; adopted for every run"
        case "retired_dropped": return "experiment retired; dropped"
        case "retired_restarted": return "experiment retired; restarted under a new key"
        case nil, "": return "no reason recorded"
        case let other?: return other.replacingOccurrences(of: "_", with: " ")
        }
    }

    /// One experiment's line, e.g. "terse output (treatment)" or
    /// "delta re-review (treatment drawn, not applied: only applies to a specific review role; this run is not one)".
    /// An `unsplit` run is treated too, and reads "unsplit, applied" or "unsplit, not applied: …".
    func detail(forKey key: String) -> String? {
        guard let arm = arms?[key] else { return nil }
        let name = Self.label(forKey: key)
        guard arm == "treatment" || arm == "unsplit" else {
            return "\(name) (\(arm.replacingOccurrences(of: "_", with: " ")))"
        }
        guard let outcome = outcomes[key] else {
            let note = hasLaunchRecord ? "application not recorded" : "no launch record"
            return "\(name) (\(arm), \(note))"
        }
        if outcome.applied { return "\(name) (\(arm), applied)" }
        let notApplied = arm == "treatment" ? "treatment drawn" : arm
        return "\(name) (\(notApplied), not applied: \(Self.reasonText(outcome.reason)))"
    }

    /// Plain-language lines for the card: one per recorded arm, or one line
    /// saying nothing was recorded.
    var lines: [String] {
        guard let arms else { return ["Experiments: not recorded"] }
        if arms.isEmpty { return ["Experiments: none"] }
        return arms.keys.sorted().compactMap { key in
            detail(forKey: key).map { "Experiment: \($0)" }
        }
    }

    /// One-line card caption; the full list is in `tooltip`.
    var caption: String {
        let lines = lines
        guard lines.count > 1 else { return lines.first ?? "Experiments: not recorded" }
        let first = lines[0]
        return "\(first) +\(lines.count - 1) more"
    }

    private static func familyStatusText(status: String, countedArm: String?) -> String {
        switch (status, countedArm) {
        case ("enrolled", let arm?): return "the PR family counts as \(arm) in the cost report"
        case ("enrolled", nil): return "enrolled, not in the cost report yet"
        case ("mixed", _): return "mixed arms across the family, excluded from the cost report"
        case ("stopped", _): return "experiment stopped, excluded from the cost report"
        case ("not_applicable", _): return "not applicable to the family's driver"
        case ("not_recorded", _): return "family arms not recorded"
        default: return "not enrolled"
        }
    }

    var tooltip: String {
        var parts = lines
        for key in family.keys.sorted() {
            guard let entry = family[key] else { continue }
            let name = Self.label(forKey: key)
            parts.append("\(name): \(Self.familyStatusText(status: entry.status, countedArm: entry.countedArm))")
        }
        if let unlisted = familyUnlistedStatus, unlisted != "not_enrolled" {
            parts.append("other experiments: \(Self.familyStatusText(status: unlisted, countedArm: nil))")
        }
        return parts.joined(separator: "\n")
    }

    /// Decode the live-state `experiments` object. A missing or malformed
    /// object is "not recorded", never a guess.
    static func parse(_ payload: Any?) -> WorkerExperiments {
        guard let object = payload as? [String: Any] else { return .notRecorded }
        let arms = (object["arms"] as? [String: Any])?.compactMapValues { $0 as? String }
        var outcomes: [String: Outcome] = [:]
        var hasLaunch = false
        if let launch = object["launch"] as? [String: Any] {
            hasLaunch = true
            for (key, value) in (launch["applications"] as? [String: Any]) ?? [:] {
                guard let entry = value as? [String: Any],
                    let applied = (entry["applied"] as? NSNumber)?.boolValue
                else { continue }
                outcomes[key] = Outcome(applied: applied, reason: entry["reason"] as? String)
            }
        }
        var family: [String: FamilyEntry] = [:]
        var familyUnlistedStatus: String?
        if let family_ = object["family"] as? [String: Any] {
            familyUnlistedStatus = family_["unlisted_status"] as? String
            for (key, value) in (family_["experiments"] as? [String: Any]) ?? [:] {
                guard let entry = value as? [String: Any], let status = entry["status"] as? String else { continue }
                family[key] = FamilyEntry(status: status, countedArm: entry["counted_arm"] as? String)
            }
        }
        return WorkerExperiments(
            arms: arms,
            outcomes: outcomes,
            hasLaunchRecord: hasLaunch,
            family: family,
            familyUnlistedStatus: familyUnlistedStatus
        )
    }
}
