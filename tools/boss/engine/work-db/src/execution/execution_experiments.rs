//! Batched read projection shared by execution RPCs and worker cards: resolves
//! requested executions, their family roots, launch outcomes, and family
//! attribution in a fixed number of statements within one read transaction.
use crate::launch_evidence::TreatmentApplication;
use crate::*;
use boss_engine_storage_values::{Enrolment, experiment_enrolment};
use boss_protocol::{
    ExecutionExperiments, ExperimentApplication, ExperimentFamily, ExperimentLaunch, FamilyEnrolmentStatus,
    FamilyExperiment, LaunchPromptState, LaunchPromptSummary,
};
use std::collections::{BTreeMap, BTreeSet};

/// The drivers an experiment key applies to (`None`: every driver).
pub type ApplicableDriversOf<'a> = &'a dyn Fn(&str) -> Option<&'static [&'static str]>;

fn protocol_applications(
    applications: &launch_evidence::TreatmentApplications,
) -> BTreeMap<String, ExperimentApplication> {
    applications
        .iter()
        .map(|(key, application)| {
            let value = match application {
                TreatmentApplication::Applied { channel } => ExperimentApplication {
                    applied: true,
                    reason: None,
                    channel: channel.clone(),
                },
                TreatmentApplication::NotApplied { reason } => ExperimentApplication {
                    applied: false,
                    reason: Some(reason.clone()),
                    channel: None,
                },
            };
            (key.clone(), value)
        })
        .collect()
}

/// One launch's prompt read for `agents prompt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPromptView {
    pub execution_id: String,
    pub state: LaunchPromptState,
    pub launch: Option<LaunchPromptSummary>,
    pub prompt: Option<String>,
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The persisted prompt of one launch (the newest when `launch_id` is
    /// `None`) with the outcomes recorded alongside it. A launch that was not
    /// recorded, or whose body retention removed, is reported as such.
    pub fn launch_prompt_view(
        &self,
        execution_id: &str,
        launch_id: Option<i64>,
        max_bytes: u32,
    ) -> Result<LaunchPromptView> {
        // Resolve the reference first so an unknown execution is an error.
        let execution = self.get_execution(execution_id)?;
        let before = launch_id.map(|id| id.saturating_add(1));
        let newest = match self.launch_evidence(&execution.id, before, 1)? {
            launch_evidence::StoredLaunchEvidence::Missing => None,
            launch_evidence::StoredLaunchEvidence::Recorded(launches) => launches.into_iter().next(),
        };
        let not_recorded = |execution_id: String| LaunchPromptView {
            execution_id,
            state: LaunchPromptState::NotRecorded,
            launch: None,
            prompt: None,
        };
        let Some(launch) = newest.filter(|launch| launch_id.is_none_or(|id| launch.launch_id == id)) else {
            return Ok(not_recorded(execution.id));
        };
        let (state, prompt) = match self.launch_prompt(&execution.id, launch.launch_id, max_bytes)? {
            launch_evidence::LaunchPrompt::Text(text) => (LaunchPromptState::Recorded, Some(text)),
            launch_evidence::LaunchPrompt::Pruned => (LaunchPromptState::Pruned, None),
            launch_evidence::LaunchPrompt::NotFound => return Ok(not_recorded(execution.id)),
        };
        let summary = LaunchPromptSummary {
            launch_id: launch.launch_id,
            driver: launch.driver,
            model: launch.model,
            transport: launch.transport,
            created_at: launch.created_at,
            prompt_bytes: launch.prompt_bytes,
            arms: launch.arms.as_deref().and_then(execution_launch_config::parse_arm_set),
            applications: protocol_applications(&launch.applications),
            instruction_payload: launch.instruction_payload,
            instruction_payloads: launch.instruction_payloads,
            experiment_directives: launch.experiment_directives,
            launch_options: launch.launch_options,
        };
        Ok(LaunchPromptView {
            execution_id: execution.id,
            state,
            launch: Some(summary),
            prompt,
        })
    }

    /// Read stored arms and launch outcomes for only the requested executions
    /// and their families. No flag lookup or assignment happens on this path;
    /// `applicable_drivers` only scopes how a family counts in the cost report.
    pub fn execution_experiments(
        &self,
        ids: &[&str],
        applicable_drivers: ApplicableDriversOf<'_>,
    ) -> Result<BTreeMap<String, ExecutionExperiments>> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let mut launch_outcomes = launch_evidence::latest_launch_applications_on(&tx, ids)?;
        let rows: Vec<(String, String, String, Option<String>)> = tx
            .prepare(
                "SELECT id, kind, work_item_id, experiment_arms FROM work_executions
                 WHERE id IN (SELECT value FROM json_each(?1))",
            )?
            .query_map([query_ensure::id_array(ids)], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let parsed_kinds: Vec<ExecutionKind> = rows
            .iter()
            .map(|(_, kind, _, _)| kind.parse().map_err(anyhow::Error::msg))
            .collect::<Result<_>>()?;
        let root_inputs: Vec<(ExecutionKind, &str)> = parsed_kinds
            .into_iter()
            .zip(rows.iter().map(|(_, _, item, _)| item.as_str()))
            .collect();
        let resolved_roots = chain_helpers::experiment_family_roots(&tx, &root_inputs)?;
        let mut executions = Vec::with_capacity(rows.len());
        let mut roots = BTreeSet::new();
        for ((id, _, _, text), root) in rows.into_iter().zip(resolved_roots) {
            roots.insert(root.clone());
            executions.push((
                id,
                root,
                text.as_deref().and_then(execution_launch_config::parse_arm_set),
            ));
        }
        let root_refs: Vec<_> = roots.iter().map(String::as_str).collect();
        let family_launches = family_outcomes::read_launch_arm_sets(&tx, &root_refs)?;
        let eligible: BTreeSet<String> = tx
            .prepare(
                "SELECT o.work_item_id FROM pr_family_outcomes o JOIN tasks t ON t.id = o.work_item_id
                 WHERE o.work_item_id IN (SELECT value FROM json_each(?1))
                   AND t.pr_url IS NOT NULL AND t.deleted_at IS NULL",
            )?
            .query_map([query_ensure::id_array(&root_refs)], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut families = BTreeMap::new();
        for root in roots {
            let family = family_launches.get(&root);
            let launches = family.map(|f| f.launches.as_slice()).unwrap_or_default();
            // Use the outcome ledger's recorded `first_driver`, matching what
            // `boss cost experiment` passes to `experiment_enrolment`.
            let first_driver = family.and_then(|f| f.first_driver.as_deref());
            let keys: BTreeSet<_> = launches
                .iter()
                .filter_map(|l| l.arms.as_ref())
                .chain(
                    executions
                        .iter()
                        .filter(|(_, r, _)| r == &root)
                        .filter_map(|(_, _, a)| a.as_ref()),
                )
                .flat_map(|arms| arms.keys().cloned())
                .collect();
            let report_eligible = eligible.contains(&root);
            let experiments = keys
                .into_iter()
                .map(|key| {
                    let arms: Vec<_> = launches.iter().map(|l| l.arm(&key)).collect();
                    let scope = applicable_drivers(&key);
                    // This path cannot look up live flags; it uses the default-on
                    // enrolment behaviour. Launch recording and cost readouts
                    // honour `kiro_experiment_enrolment` themselves.
                    let value = match experiment_enrolment(&arms, first_driver, scope, true) {
                        Enrolment::Arm(arm) => FamilyExperiment {
                            status: FamilyEnrolmentStatus::Enrolled,
                            counted_arm: report_eligible.then(|| arm.to_owned()),
                        },
                        Enrolment::NotEnrolled => FamilyExperiment {
                            status: FamilyEnrolmentStatus::NotEnrolled,
                            counted_arm: None,
                        },
                        Enrolment::NotRecorded => FamilyExperiment {
                            status: FamilyEnrolmentStatus::NotRecorded,
                            counted_arm: None,
                        },
                        Enrolment::NotApplicable => FamilyExperiment {
                            status: FamilyEnrolmentStatus::NotApplicable,
                            counted_arm: None,
                        },
                        Enrolment::Mixed => FamilyExperiment {
                            status: FamilyEnrolmentStatus::Mixed,
                            counted_arm: None,
                        },
                        Enrolment::Stopped => FamilyExperiment {
                            status: FamilyEnrolmentStatus::Stopped,
                            counted_arm: None,
                        },
                    };
                    (key, value)
                })
                .collect();
            let first = launches.first();
            families.insert(
                root.clone(),
                ExperimentFamily {
                    root_id: root,
                    report_eligible,
                    first_execution_id: first.map(|l| l.execution_id.clone()),
                    first_launch_arms: first.and_then(|l| l.arms.clone()),
                    experiments,
                    unlisted_status: if launches.is_empty() || launches.iter().any(|l| l.arms.is_none()) {
                        FamilyEnrolmentStatus::NotRecorded
                    } else {
                        FamilyEnrolmentStatus::NotEnrolled
                    },
                },
            );
        }
        let result = executions
            .into_iter()
            .map(|(id, root, arms)| {
                let launch = launch_outcomes
                    .remove(&id)
                    .map(|(launch_id, applications)| ExperimentLaunch {
                        launch_id,
                        applications: protocol_applications(&applications),
                    });
                (
                    id,
                    ExecutionExperiments {
                        arms,
                        launch,
                        family: families.get(&root).cloned(),
                    },
                )
            })
            .collect();
        tx.commit()?;
        Ok(result)
    }
}

#[cfg(test)]
#[path = "execution_experiments_tests.rs"]
mod tests;
