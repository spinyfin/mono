//! Work-item fixture creators for tests that link the production
//! `boss_work_db`.
//!
//! Each method forwards to the production creator with an explicit fixture
//! request trigger. Going through this trait keeps those call sites in one
//! place, so a change to the creators is made here rather than in every test.
//!
//! work-db's own unit tests, and tests built against its test-support variant,
//! call `WorkDb` directly.

use anyhow::Result;
use boss_protocol::{
    CreateChoreInput, CreateInvestigationInput, CreateProjectInput, CreateRevisionInput, CreateTaskInput, CreationTrigger,
    LAST_STATUS_ACTOR_ENGINE, Project, Task,
};
use boss_work_db::WorkDbTestCreators;
use boss_work_db::{PrStateChecker, WorkDb};

/// Fixture creators on [`WorkDb`].
pub trait WorkDbFixtures {
    /// Creates a task fixture as the engine actor.
    fn fixture_task(&self, input: CreateTaskInput) -> Result<Task>;

    /// Creates a task fixture as the supplied actor.
    fn fixture_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task>;

    /// Creates a chore fixture as the engine actor.
    fn fixture_chore(&self, input: CreateChoreInput) -> Result<Task>;

    /// Creates a chore fixture as the supplied actor.
    fn fixture_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task>;

    /// Forwards to [`WorkDb::create_investigation`].
    fn fixture_investigation(&self, input: CreateInvestigationInput) -> Result<Task>;

    /// Creates a project fixture as the engine actor.
    fn fixture_project(&self, input: CreateProjectInput) -> Result<Project>;

    /// Creates a revision fixture as the engine actor.
    fn fixture_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task>;

    /// Creates a revision fixture as the supplied actor.
    fn fixture_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task>;
}

impl WorkDbFixtures for WorkDb {
    fn fixture_task(&self, input: CreateTaskInput) -> Result<Task> {
        self.fixture_task_as_actor(input, LAST_STATUS_ACTOR_ENGINE)
    }

    fn fixture_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task> {
        let trigger = fixture_trigger(actor, input.created_via.as_deref());
        self.create_task_with_creation_provenance(input, actor, None, None, trigger)
    }

    fn fixture_chore(&self, input: CreateChoreInput) -> Result<Task> {
        self.fixture_chore_as_actor(input, LAST_STATUS_ACTOR_ENGINE)
    }

    fn fixture_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task> {
        let trigger = fixture_trigger(actor, input.created_via.as_deref());
        self.create_chore_with_creation_provenance(input, actor, None, None, trigger)
    }

    fn fixture_investigation(&self, input: CreateInvestigationInput) -> Result<Task> {
        self.create_investigation(input)
    }

    fn fixture_project(&self, input: CreateProjectInput) -> Result<Project> {
        self.create_project_as_actor_with_provenance(
            input,
            LAST_STATUS_ACTOR_ENGINE,
            None,
            fixture_trigger(LAST_STATUS_ACTOR_ENGINE, None),
        )
    }

    fn fixture_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task> {
        self.fixture_revision_as_actor(input, pr_checker, LAST_STATUS_ACTOR_ENGINE)
    }

    fn fixture_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task> {
        let trigger = fixture_trigger(actor, input.created_via.as_deref());
        self.create_revision_with_creation_provenance(input, pr_checker, actor, None, None, trigger)
    }
}

fn fixture_trigger(actor: &str, created_via: Option<&str>) -> CreationTrigger {
    CreationTrigger::DirectRequest {
        actor: actor.to_owned(),
        created_via: created_via.unwrap_or("test_fixture").to_owned(),
    }
}
