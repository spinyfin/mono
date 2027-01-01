//! Work-item fixture creators for tests that link the production
//! `boss_work_db`.
//!
//! Each method only forwards to the `WorkDb` convenience creator of the same
//! shape. Going through this trait keeps those call sites in one place, so a
//! change to the creators is made here rather than in every test.
//!
//! work-db's own unit tests, and tests built against its test-support variant,
//! call `WorkDb` directly.

use anyhow::Result;
use boss_protocol::{
    CreateChoreInput, CreateInvestigationInput, CreateProjectInput, CreateRevisionInput, CreateTaskInput, Project, Task,
};
use boss_work_db::WorkDbTestCreators;
use boss_work_db::WriteAttribution;
use boss_work_db::{PrStateChecker, WorkDb};

/// Fixture creators on [`WorkDb`].
pub trait WorkDbFixtures {
    /// Forwards to [`WorkDb::create_task`].
    fn fixture_task(&self, input: CreateTaskInput) -> Result<Task>;

    /// Forwards to [`WorkDb::create_task_with_attribution`].
    fn fixture_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task>;

    /// Forwards to [`WorkDb::create_chore`].
    fn fixture_chore(&self, input: CreateChoreInput) -> Result<Task>;

    /// Forwards to [`WorkDb::create_chore_with_attribution`].
    fn fixture_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task>;

    /// Forwards to [`WorkDb::create_investigation`].
    fn fixture_investigation(&self, input: CreateInvestigationInput) -> Result<Task>;

    /// Forwards to [`WorkDb::create_project`].
    fn fixture_project(&self, input: CreateProjectInput) -> Result<Project>;

    /// Forwards to [`WorkDb::create_revision`].
    fn fixture_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task>;

    /// Forwards to [`WorkDb::create_revision_with_attribution`].
    fn fixture_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task>;
}

impl WorkDbFixtures for WorkDb {
    fn fixture_task(&self, input: CreateTaskInput) -> Result<Task> {
        self.create_task(input)
    }

    fn fixture_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task> {
        self.create_task_with_attribution(
            input,
            WriteAttribution {
                actor,
                provenance: None,
            },
        )
    }

    fn fixture_chore(&self, input: CreateChoreInput) -> Result<Task> {
        self.create_chore(input)
    }

    fn fixture_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task> {
        self.create_chore_with_attribution(
            input,
            WriteAttribution {
                actor,
                provenance: None,
            },
        )
    }

    fn fixture_investigation(&self, input: CreateInvestigationInput) -> Result<Task> {
        self.create_investigation(input)
    }

    fn fixture_project(&self, input: CreateProjectInput) -> Result<Project> {
        self.create_project(input)
    }

    fn fixture_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task> {
        self.create_revision(input, pr_checker)
    }

    fn fixture_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task> {
        self.create_revision_with_attribution(
            input,
            pr_checker,
            WriteAttribution {
                actor,
                provenance: None,
            },
        )
    }
}
