//! Compile Rust targets before every `cube workspace push` in a Bazel repository.

use std::path::Path;

use crate::app::errors::{CubeError, Result};
use crate::app::stage::run_stage;
use crate::command_runner::{CommandRunner, RealCommandRunner};

/// Every `cube workspace push` in a Bazel repository runs this gate after
/// checkleft. Mechanical resolutions motivate it because they have no worker
/// session to perform a build gate. Query all Rust targets (including manual
/// tests), skipping platform-incompatible targets, so errors in
/// consumers and files that merged without a conflict are caught too. This
/// avoids configuring unrelated platform-specific apps in mixed repositories.
/// Bazel handles caching and compatibility; the gate does not execute tests.
pub(super) fn run_resolution_build_gate(runner: &dyn CommandRunner, cwd: &Path) -> Result<()> {
    if !["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
        .iter()
        .any(|marker| cwd.join(marker).is_file())
    {
        return Ok(());
    }
    run_stage("building Rust targets before workspace push", || {
        let targets = runner.run(&RealCommandRunner::invocation(
            cwd,
            "bazel",
            &["query", "kind('rust_.* rule', //...)", "--output=label"],
        ))?;
        if targets.trim().is_empty() {
            return Ok(());
        }
        let mut args = vec!["build", "--skip_incompatible_explicit_targets", "--"];
        args.extend(targets.split_whitespace());
        runner
            .run(&RealCommandRunner::invocation(cwd, "bazel", &args))
            .map(|_| ())
            .map_err(|error| {
                CubeError::InvalidArgument(format!("Resolution push blocked: Bazel Rust build failed: {error}"))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_runner::CommandInvocation;
    use std::cell::Cell;

    struct BuildRunner {
        fail: bool,
        query_fails: bool,
        called: Cell<bool>,
    }

    impl CommandRunner for BuildRunner {
        fn run(&self, invocation: &CommandInvocation) -> Result<String> {
            assert_eq!(invocation.program, "bazel");
            if invocation.args[0] == "query" {
                if self.query_fails {
                    return Err(CubeError::InvalidArgument("query failed".into()));
                }
                return Ok("//fixture:manual_rust_test\n".into());
            }
            assert_eq!(
                invocation.args,
                [
                    "build",
                    "--skip_incompatible_explicit_targets",
                    "--",
                    "//fixture:manual_rust_test"
                ]
            );
            self.called.set(true);
            if self.fail {
                Err(CubeError::InvalidArgument("consumer does not compile".into()))
            } else {
                Ok(String::new())
            }
        }
    }

    #[test]
    fn bazel_resolutions_require_a_successful_build() {
        for marker in ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"] {
            for (fail, query_fails) in [(false, false), (true, false), (false, true)] {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(marker), "").unwrap();
                let runner = BuildRunner {
                    fail,
                    query_fails,
                    called: Cell::new(false),
                };
                let result = run_resolution_build_gate(&runner, dir.path());
                assert_eq!(runner.called.get(), !query_fails);
                assert_eq!(result.is_err(), fail || query_fails);
                if let Err(error) = result {
                    assert!(error.to_string().contains(if query_fails {
                        "query failed"
                    } else {
                        "consumer does not compile"
                    }));
                }
            }
        }
    }

    #[test]
    fn other_repositories_do_not_require_bazel() {
        let dir = tempfile::tempdir().unwrap();
        let runner = BuildRunner {
            fail: true,
            query_fails: true,
            called: Cell::new(false),
        };
        run_resolution_build_gate(&runner, dir.path()).unwrap();
        assert!(!runner.called.get());
    }
}
