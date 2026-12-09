use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Observe,
    Enforce,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Documentation,
    DashboardPresentation,
    TestStrengthening,
    SourceComments,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    Chore,
    Task,
    ProjectTask,
    Other,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Trivial,
    Small,
    Other,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Repair {
    CiFix,
    ConflictRemediation,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryRule {
    pub kind: Category,
    pub paths: Vec<String>,
    pub rubric: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct PolicyDocument {
    pub schema_version: u32,
    pub criteria_version: String,
    pub mode: Mode,
    pub max_files: u64,
    pub max_changed_lines: u64,
    pub allowed_root_kinds: Vec<RootKind>,
    pub allowed_efforts: Vec<Effort>,
    pub excluded_repairs: Vec<Repair>,
    pub categories: Vec<CategoryRule>,
    pub deny_paths: Vec<String>,
    pub semantic_rubric: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Added,
    Modified,
    Deleted,
    Renamed,
    Unknown,
}

/// Only `RegularText` is acceptable. The caller must inspect modes, generated
/// markers and binary metadata; a patch alone does not establish the file kind.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    RegularText,
    Binary,
    Symlink,
    Submodule,
    ModeChanged,
    Generated,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ChangedFile {
    pub path: String,
    pub previous_path: Option<String>,
    pub change: Change,
    pub kind: FileKind,
    pub additions: u64,
    pub deletions: u64,
    pub patch_complete: bool,
}

/// Complete PR comparison, not a last-commit diff. `complete` attests pagination,
/// totals and stable head/base identities before and after collection. Unknown
/// evidence must be represented by false/Unknown, never an optimistic default.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub complete: bool,
    pub reported_files: u64,
    pub files: Vec<ChangedFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub inventory: Inventory,
    pub root_kind: RootKind,
    pub effort: Effort,
    /// None means ancestry was not completely established; empty means no repairs.
    pub repairs: Option<Vec<Repair>>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    IncompleteInventory,
    FileCount,
    ChangedLines,
    InvalidPath(String),
    DuplicatePath(String),
    DeniedPath(String),
    UnlistedPath(String),
    AmbiguousCategory(String),
    UnsupportedChange(String),
    UnsupportedFileKind(String),
    IncompletePatch(String),
    RootKind,
    Effort,
    UnknownRepairHistory,
    RepairHistory,
}

/// A pass is only permission to continue gathering evidence, never to merge.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    EligibleForFurtherReview,
    ManualRequired,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Evaluation {
    pub verdict: Verdict,
    pub mode: Mode,
    pub policy_digest: String,
    pub categories: Vec<Category>,
    pub reasons: Vec<Reason>,
}
