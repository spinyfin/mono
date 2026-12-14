//! Classification uses facts fixed before routing, never the available fleet.

use boss_protocol::{ExecutionKind, TaskKind};
use serde::{Deserialize, Serialize};

macro_rules! work_classes {
    ($($class:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum WorkClass { $($class),+ }

        impl WorkClass {
            pub const ALL: &[Self] = &[$(Self::$class),+];
        }
    };
}

work_classes! {
    Implementation, Investigation, Design, RevisionConflict, RevisionCi,
    RevisionReview, RevisionOther, ReviewMember, ReviewSolo, ReviewSupervisor,
    ReviewGuide, AnswerAgent, ReviewPostMerge, AutomationTriage, Progression,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Band {
    Finish,
    Start,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRole {
    Member,
    Solo,
    Supervisor,
    PostMerge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
pub struct WorkContext {
    pub execution_kind: ExecutionKind,
    pub task_kind: TaskKind,
    #[builder(default)]
    pub created_via: String,
    pub review_role: Option<ReviewRole>,
    #[builder(default)]
    pub critical: bool,
}

impl WorkContext {
    pub fn class(&self) -> WorkClass {
        use ExecutionKind as E;
        use WorkClass as W;
        match self.execution_kind {
            E::TaskImplementation | E::ChoreImplementation => {
                if self.task_kind == TaskKind::Revision {
                    self.revision_class()
                } else {
                    W::Implementation
                }
            }
            E::RevisionImplementation => self.revision_class(),
            E::InvestigationImplementation => W::Investigation,
            E::ProductDesign | E::ProjectDesign => W::Design,
            E::ConflictResolution => W::RevisionConflict,
            E::CiRemediation => W::RevisionCi,
            E::PrReview => match self.review_role.unwrap_or(ReviewRole::Solo) {
                ReviewRole::Member => W::ReviewMember,
                ReviewRole::Solo => W::ReviewSolo,
                ReviewRole::Supervisor => W::ReviewSupervisor,
                ReviewRole::PostMerge => W::ReviewPostMerge,
            },
            E::PrReviewGuide => W::ReviewGuide,
            E::AnswerAgent => W::AnswerAgent,
            E::AutomationTriage => W::AutomationTriage,
            E::Progression => W::Progression,
        }
    }

    fn revision_class(&self) -> WorkClass {
        if self
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX)
        {
            WorkClass::RevisionConflict
        } else if self.created_via.starts_with(boss_protocol::CREATED_VIA_CI_FIX_PREFIX) {
            WorkClass::RevisionCi
        } else if self
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX)
        {
            WorkClass::RevisionReview
        } else {
            WorkClass::RevisionOther
        }
    }

    pub fn band(&self) -> Band {
        if self.critical {
            Band::Finish
        } else {
            self.class().band()
        }
    }
}

impl WorkClass {
    pub fn band(self) -> Band {
        match self {
            Self::Implementation | Self::Investigation | Self::Design => Band::Start,
            Self::ReviewPostMerge | Self::AutomationTriage | Self::Progression => Band::Background,
            Self::RevisionConflict
            | Self::RevisionCi
            | Self::RevisionReview
            | Self::RevisionOther
            | Self::ReviewMember
            | Self::ReviewSolo
            | Self::ReviewSupervisor
            | Self::ReviewGuide
            | Self::AnswerAgent => Band::Finish,
        }
    }
}
