//! Declarative plans. Validation is lexical; the runner must additionally
//! resolve paths beneath owned roots without following escaping symlinks.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturePlan {
    pub version: u32,
    pub build: Build,
    #[serde(default)]
    pub fixtures: Vec<Fixture>,
    pub states: Vec<State>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    pub targets: Vec<String>,
    #[serde(default)]
    pub argv: Vec<String>,
    pub artifacts: BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub target: String,
    pub kind: ArtifactKind,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Executable,
    AppBundle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Argument {
    Literal { value: String },
    Path { root: Root, path: String },
    FixtureSocket { fixture: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Root {
    Workspace,
    Artifacts,
    Scratch,
    Output,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub executable: Argument,
    #[serde(default)]
    pub argv: Vec<Argument>,
    /// Relative to the workspace; "." names the workspace itself.
    pub cwd: String,
    /// A runner starts from an empty environment plus its own safe defaults.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub name: String,
    pub command: Command,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub name: String,
    pub app: Command,
    pub capture: Capture,
    pub output_png: String,
    pub timeout_ms: u64,
    #[serde(default)]
    pub reuse_previous_app: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum Capture {
    /// Successful process exit is required in addition to the declared PNG.
    AppProduced,
    /// The driver signals the job control pipe; a file appearing is insufficient.
    Window { driver: Command, window: WindowSelector },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowSelector {
    /// A name the driver declares for a window number in its readiness message.
    Identifier(String),
    /// The complete, case-sensitive title of one on-screen window.
    ExactTitle(String),
}

#[derive(Debug, thiserror::Error)]
#[error("invalid capture plan: {0}")]
pub struct PlanError(pub String);

fn require(ok: bool, message: &str) -> Result<(), PlanError> {
    if ok { Ok(()) } else { Err(PlanError(message.into())) }
}

fn text(value: &str) -> bool {
    value.len() <= 4096 && !value.contains('\0')
}

fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Portable lexical path check, including Windows separators on Unix hosts.
pub fn relative_path(path: &str) -> bool {
    text(path)
        && !path.contains(['\\', ':'])
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Capture modes a plan requires from the installed runner.
pub fn required_modes(plan: &CapturePlan) -> Vec<&'static str> {
    let mut required = Vec::new();
    if !plan.fixtures.is_empty() {
        required.push("fixtures/1");
    }
    if plan.states.iter().any(|s| matches!(s.capture, Capture::AppProduced)) {
        required.push("app-produced-capture/1");
    }
    if plan.states.iter().any(|s| matches!(s.capture, Capture::Window { .. })) {
        required.push("window-capture/1");
    }
    if plan.states.iter().any(|s| s.reuse_previous_app) {
        required.push("app-reuse/1");
    }
    required
}

impl CapturePlan {
    pub fn decode(bytes: &[u8]) -> Result<Self, PlanError> {
        require(bytes.len() <= crate::MAX_PLAN_BYTES, "plan exceeds byte limit")?;
        let plan: Self = serde_json::from_slice(bytes).map_err(|e| PlanError(e.to_string()))?;
        plan.validate()?;
        Ok(plan)
    }

    /// Narrow the plan to the `selected` states, in plan order. An empty
    /// selection keeps every state.
    pub fn select_states(&mut self, selected: &[String]) -> Result<(), PlanError> {
        if selected.is_empty() {
            return Ok(());
        }
        let names: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
        require(
            names.len() == selected.len()
                && names
                    .iter()
                    .all(|name| self.states.iter().any(|state| state.name == *name)),
            "selected capture states must exist and be unique",
        )?;
        let mut previous_selected = false;
        self.states.retain_mut(|state| {
            let keep = names.contains(state.name.as_str());
            // A skipped predecessor did not launch an app. Start this state's
            // declared command rather than silently capturing an extra state.
            state.reuse_previous_app &= previous_selected;
            previous_selected = keep;
            keep
        });
        Ok(())
    }

    pub fn validate(&self) -> Result<(), PlanError> {
        require(self.version == crate::PLAN_VERSION, "unsupported plan version")?;
        require(
            !self.states.is_empty() && self.states.len() <= 64,
            "expected 1..64 states",
        )?;
        require(self.fixtures.len() <= 16, "too many fixtures")?;
        self.build.validate()?;
        let mut fixtures = BTreeSet::new();
        for fixture in &self.fixtures {
            require(
                name(&fixture.name) && fixtures.insert(fixture.name.as_str()),
                "invalid or duplicate fixture",
            )?;
            require(fixture.timeout_ms > 0, "fixture timeout must be finite and nonzero")?;
        }
        for fixture in &self.fixtures {
            fixture.command.validate(&fixtures)?;
        }
        let mut states = BTreeSet::new();
        let mut outputs = BTreeSet::new();
        for (index, state) in self.states.iter().enumerate() {
            require(
                name(&state.name) && states.insert(&state.name),
                "invalid or duplicate state",
            )?;
            require(
                relative_path(&state.output_png)
                    && state.output_png.ends_with(".png")
                    && outputs.insert(&state.output_png),
                "invalid or duplicate PNG output",
            )?;
            require(state.timeout_ms > 0, "state timeout must be finite and nonzero")?;
            require(
                index > 0 || !state.reuse_previous_app,
                "first state cannot reuse an app",
            )?;
            if state.reuse_previous_app {
                require(
                    matches!(self.states[index - 1].capture, Capture::Window { .. }),
                    "reused app requires previous state to keep the app running",
                )?;
                require(
                    state.app == self.states[index - 1].app,
                    "reused app must keep its launch command",
                )?;
            }
            state.app.validate(&fixtures)?;
            match &state.capture {
                Capture::AppProduced => require(!state.reuse_previous_app, "app-produced mode requires process exit")?,
                Capture::Window { driver, window } => {
                    driver.validate(&fixtures)?;
                    let (WindowSelector::Identifier(value) | WindowSelector::ExactTitle(value)) = window;
                    require(!value.is_empty() && text(value), "window selector must be explicit")?;
                }
            }
        }
        Ok(())
    }
}

impl Build {
    fn validate(&self) -> Result<(), PlanError> {
        require(
            !self.targets.is_empty() && self.targets.len() <= 64,
            "expected 1..64 build targets",
        )?;
        for target in &self.targets {
            require(
                target.starts_with("//") && text(target) && !target.chars().any(char::is_whitespace),
                "expected workspace Bazel label",
            )?;
        }
        // Only resource scheduling options; arbitrary configs and action env
        // could disable caching, inject secrets or change the executor.
        require(self.argv.len() <= 16, "too many Bazel arguments")?;
        for arg in &self.argv {
            let valid = ["--jobs=", "--compilation_mode="].iter().any(|prefix| {
                arg.strip_prefix(prefix).is_some_and(|value| match *prefix {
                    "--jobs=" => value.parse::<u16>().is_ok_and(|n| n > 0),
                    _ => matches!(value, "fastbuild" | "dbg" | "opt"),
                })
            });
            require(valid, "Bazel argument is not allowlisted")?;
        }
        require(
            !self.artifacts.is_empty() && self.artifacts.len() <= 64,
            "expected 1..64 artifacts",
        )?;
        for (key, artifact) in &self.artifacts {
            require(
                name(key) && relative_path(&artifact.path) && self.targets.contains(&artifact.target),
                "invalid build artifact mapping",
            )?;
        }
        Ok(())
    }
}

impl Command {
    fn validate(&self, fixtures: &BTreeSet<&str>) -> Result<(), PlanError> {
        require(
            self.cwd == "." || relative_path(&self.cwd),
            "cwd must be workspace-relative",
        )?;
        require(
            matches!(
                self.executable,
                Argument::Path {
                    root: Root::Workspace | Root::Artifacts,
                    ..
                }
            ),
            "executable must name a workspace or artifact path",
        )?;
        self.executable.validate(fixtures)?;
        require(self.argv.len() <= 256, "too many command arguments")?;
        for arg in &self.argv {
            arg.validate(fixtures)?;
        }
        for (key, value) in &self.env {
            // Closed allowlist rejects credentials and service-control variables
            // (including production sockets, TLS paths and dynamic loaders).
            require(
                matches!(key.as_str(), "LANG" | "LC_ALL" | "TZ"),
                "environment variable is not allowlisted",
            )?;
            require(text(value) && value.len() <= 128, "invalid environment value")?;
        }
        Ok(())
    }
}

impl Argument {
    fn validate(&self, fixtures: &BTreeSet<&str>) -> Result<(), PlanError> {
        match self {
            Self::Literal { value } => require(text(value), "invalid literal argument"),
            Self::Path { path, .. } => require(relative_path(path), "substitution path must be relative"),
            Self::FixtureSocket { fixture } => require(fixtures.contains(fixture.as_str()), "unknown fixture socket"),
        }
    }
}
