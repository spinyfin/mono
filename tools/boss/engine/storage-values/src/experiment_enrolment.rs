use boss_protocol::DRIVER_SLUG_KIRO;

use crate::RecordedLaunchArm;

const STOPPED: &str = "stopped";
const NOT_APPLICABLE: &str = "not_applicable";
const NOT_ELIGIBLE: &str = "not_eligible";
const UNSPLIT: &str = "unsplit";

/// Where one family stands for one experiment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enrolment<'a> {
    /// Every launched execution recorded a valid arm set without this key.
    NotEnrolled,
    /// No execution recorded this key, and at least one launch had missing or
    /// unreadable arm data (or no execution launched before merge).
    NotRecorded,
    /// Launched while the experiment was running, on a driver outside the
    /// experiment's applicable drivers (or every launch recorded
    /// `not_applicable`).
    NotApplicable,
    /// The family cannot run the experiment's treatment: every launch that
    /// recorded the experiment recorded `not_eligible`. Decided before an arm
    /// was drawn, so the family is in neither arm.
    NotEligible,
    /// Every launched execution recorded `unsplit`: the family was first
    /// assigned while the experiment treated every family, so it was never
    /// randomised and is in neither arm.
    Unsplit,
    /// Every launched execution recorded this one arm.
    Arm(&'a str),
    /// Launched executions recorded different arms, or some recorded this key
    /// while another recorded none.
    Mixed,
    /// Some execution recorded `stopped`.
    Stopped,
}

/// Classify a family from the arms its launched executions recorded for one
/// experiment. `first_driver` and `applicable_drivers` scope the experiment to
/// the drivers it applies to; `None` for the latter means every driver.
pub fn experiment_enrolment<'a>(
    arms: &'a [RecordedLaunchArm],
    first_driver: Option<&str>,
    applicable_drivers: Option<&[&str]>,
) -> Enrolment<'a> {
    let mut recorded = arms.iter().filter_map(|arm| match arm {
        RecordedLaunchArm::Arm(value) => Some(value.as_str()),
        RecordedLaunchArm::NotEnrolled | RecordedLaunchArm::NotRecorded => None,
    });
    let Some(first) = recorded.next() else {
        if !arms.is_empty() && arms.iter().all(|arm| matches!(arm, RecordedLaunchArm::NotEnrolled)) {
            return Enrolment::NotEnrolled;
        }
        return Enrolment::NotRecorded;
    };
    if first_driver == Some(DRIVER_SLUG_KIRO) {
        // Credit-billed Kiro families expose credits rather than exact token
        // classes and are never applicable to token experiments, even if an
        // experiment names `kiro` in `applicable_drivers`.
        return Enrolment::NotApplicable;
    }
    if let Some(drivers) = applicable_drivers {
        let applicable = first_driver.is_some_and(|driver| drivers.contains(&driver));
        if !applicable {
            return Enrolment::NotApplicable;
        }
    }
    if arms
        .iter()
        .all(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value == NOT_APPLICABLE))
    {
        return Enrolment::NotApplicable;
    }
    // Eligibility is a fact about the family, decided once and never
    // withdrawn, so launches that recorded nothing for the experiment (it had
    // stopped by then) do not make the family mixed.
    if arms
        .iter()
        .all(|arm| !matches!(arm, RecordedLaunchArm::Arm(value) if value != NOT_ELIGIBLE))
    {
        return Enrolment::NotEligible;
    }
    if arms
        .iter()
        .any(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value == STOPPED))
    {
        return Enrolment::Stopped;
    }
    // Everything launched must have recorded the arm the family enrolled in;
    // a launch that recorded nothing for the experiment is as mixed as one that
    // recorded the other arm.
    if arms
        .iter()
        .all(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value == first))
    {
        if first == UNSPLIT {
            Enrolment::Unsplit
        } else {
            Enrolment::Arm(first)
        }
    } else {
        Enrolment::Mixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiro_is_not_applicable_even_when_explicitly_listed() {
        let arms = [RecordedLaunchArm::Arm("treatment".to_owned())];
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), None),
            Enrolment::NotApplicable
        );
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), Some(&[DRIVER_SLUG_KIRO])),
            Enrolment::NotApplicable
        );
        assert_eq!(
            experiment_enrolment(&arms, Some("claude"), Some(&["claude", DRIVER_SLUG_KIRO])),
            Enrolment::Arm("treatment")
        );
    }

    fn recorded(values: &[&str]) -> Vec<RecordedLaunchArm> {
        values
            .iter()
            .map(|value| RecordedLaunchArm::Arm((*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_family_that_cannot_run_the_treatment_is_not_eligible_and_in_neither_arm() {
        assert_eq!(
            experiment_enrolment(&recorded(&["not_eligible", "not_eligible"]), Some("claude"), None),
            Enrolment::NotEligible
        );
        // The experiment stopping afterwards does not turn the family mixed.
        let mut after_stop = recorded(&["not_eligible"]);
        after_stop.push(RecordedLaunchArm::NotEnrolled);
        assert_eq!(
            experiment_enrolment(&after_stop, Some("claude"), None),
            Enrolment::NotEligible
        );
        // A family that also holds an arm was assigned one, so it is not
        // relabelled: both arms keep the same rule.
        for arm in ["treatment", "control"] {
            assert_eq!(
                experiment_enrolment(&recorded(&[arm, "not_eligible"]), Some("claude"), None),
                Enrolment::Mixed
            );
        }
    }

    #[test]
    fn a_family_first_assigned_without_a_split_is_unsplit_and_in_neither_arm() {
        assert_eq!(
            experiment_enrolment(&recorded(&["unsplit", "unsplit"]), Some("claude"), None),
            Enrolment::Unsplit
        );
        assert_eq!(
            experiment_enrolment(&recorded(&["unsplit", "stopped"]), Some("claude"), None),
            Enrolment::Stopped
        );
        for arm in ["treatment", "control"] {
            assert_eq!(
                experiment_enrolment(&recorded(&[arm, "unsplit"]), Some("claude"), None),
                Enrolment::Mixed
            );
            // An arm a family holds is counted the same way whichever arm it is.
            assert_eq!(
                experiment_enrolment(&recorded(&[arm, arm, arm]), Some("claude"), None),
                Enrolment::Arm(arm)
            );
        }
    }
}
