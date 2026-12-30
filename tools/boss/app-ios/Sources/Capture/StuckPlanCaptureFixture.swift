// Fixtures never ship to a physical device. macOS is included for unit tests.
#if targetEnvironment(simulator) || os(macOS)

/// A full-length stuck-plan question as the engine writes it: five passages of
/// about a hundred words and three open findings.
enum StuckPlanCaptureFixture {
    static let text = """
        The plan is stuck. Proving that every guarded code path ran needs counting machinery, and each review finds another case it misses. How should it proceed?
        """

    static let explanation = """
        Context:
        Why the plan is stuck: The design requires proof that every guarded code path has actually executed before a switch may be removed. Some of those paths only run when a rarely used switch is turned on, or when a host loses its network connection halfway through a write. Proving they ran needs a counter at each path, a durable place to keep the counts, a rule for counters that reset when the service restarts, and a way to tell a path that never ran from a path whose count was lost. Each review round finds another case the counting rule does not cover, and each fix adds another moving part to review.
        Across reviews: The first review asked for rollback coverage on the two new tables and a named owner for the backfill. The author added both, and the plan grew from nineteen to twenty one changes. The second review then found that the new coverage could not observe code paths guarded by switches that are almost never turned on. The author answered by adding a counter per guarded path and a rule that a switch may only be removed once its counter has moved. The third review found three further gaps in that counting rule, each needing its own change, so findings have stayed open while the plan kept growing.
        Is the requirement worth its cost? Not at its current price. The requirement accounts for seven of the twenty one planned changes and all three findings that are still open. What it buys is certainty that a removed switch guarded code which had run at least once, which would catch a path that was broken from the day it shipped. That is a real but narrow risk. The service already records how long each switch has been enabled in production and whether errors rose during that time, and those records answer the question the owner actually asks before removing a switch, which is whether it has been safely on for long enough.
        Simpler approach: Use the enabled-duration records the service already keeps to decide when a switch can be removed. A switch becomes removable once it has been on in production for two weeks with no rise in errors attributed to it, and the person removing it confirms that in the pull request. No new counters, tables or reset rules are needed, so the seven changes that exist only to prove execution drop out of the plan, together with the three open findings about how counts are kept. The remaining fourteen changes deliver the cleanup workflow, the reminder and the audit entry unchanged, and the plan can start as soon as it is reviewed.
        Tradeoff: The workflow will no longer prove that a guarded path ran before its switch is removed. A path that only executes in a rare failure, such as a lost connection during a write, could have been broken since it shipped and nobody would learn that from the cleanup step. It would surface the first time the failure happens in production, with the switch already gone and no quick way to turn the old behaviour back on. The two week window reduces that risk for common paths but does nothing for rare ones, so the owner would be accepting it knowingly for every switch the workflow removes.
        Requirement to drop: Proof that every guarded code path executed, recorded per path, before any switch is removed.

        Use simpler approach:
        Sends that approach and its accepted tradeoff to the design worker as your direction. Earlier findings about the dropped requirement no longer apply; unrelated findings still do. The revised plan must be reviewed again.
        Approve as-is:
        Accepts the current plan with all open findings unfixed; implementation tasks can be created once the design is merged.
        Send back:
        Send back resumes design revision with the existing requirements and open findings.
        Recommendation:
        I recommend Use simpler approach.
        Why: Records the service already keeps show how long each switch has been safely on, so seven changes and all three open findings drop out.
        What you give up: A rarely run path that was broken from the start would only be discovered after its switch is gone.
        Details:
        Open findings:
        - The counting rule loses every count when the service restarts, so a switch that was exercised last week looks unexercised and can never be removed.
        - Two of the guarded paths run on the host agent, which has no way to write to the table the plan keeps its counts in.
        - The plan removes a switch once its counter has moved, but a path that moved the counter and then failed would count as proven.
        """
}
#endif
