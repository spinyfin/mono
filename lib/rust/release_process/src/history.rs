//! Full Git history for release change detection and notes.
use std::path::Path;
use std::time::Duration;

use crate::{Command, CommandRunner};
use anyhow::{Result, bail};

const ATTEMPTS: usize = 3;
const BACKOFF: Duration = Duration::from_secs(5);
const FETCH_TIMEOUT: Duration = Duration::from_secs(300);

/// Recheck shallow state before each fetch: another process or an interrupted
/// fetch may have already completed the unshallow operation.
pub fn ensure_full_history(runner: &impl CommandRunner, repo_path: Option<&Path>) -> Result<()> {
    let git = |args: &[&str]| {
        let mut argv = Vec::new();
        if let Some(path) = repo_path {
            argv.extend(["-C".to_owned(), path.display().to_string()]);
        }
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        Command::new("git", argv)
    };
    let shallow_cmd = git(&["rev-parse", "--is-shallow-repository"]);
    let fetch_cmd = git(&["fetch", "--unshallow", "origin"]);
    let mut last_error = String::new();
    for attempt in 1..=ATTEMPTS {
        let shallow = runner.run_with_timeout(&shallow_cmd, Duration::from_secs(30))?;
        if !shallow.success {
            bail!("{} failed: {}", shallow_cmd.line(), shallow.stderr.trim());
        }
        match shallow.stdout.trim() {
            "false" => return Ok(()),
            "true" => {}
            value => bail!("git rev-parse --is-shallow-repository returned unexpected value `{value}`"),
        }
        match runner.run_with_timeout(&fetch_cmd, FETCH_TIMEOUT) {
            Ok(output) if output.success => return Ok(()),
            Ok(output) => last_error = format!("{} failed: {}", fetch_cmd.line(), output.stderr.trim()),
            Err(error) => last_error = error.to_string(),
        }
        if attempt < ATTEMPTS {
            let delay = BACKOFF.saturating_mul(attempt as u32);
            eprintln!(
                "git fetch --unshallow attempt {attempt}/{ATTEMPTS} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    bail!("could not unshallow checkout after {ATTEMPTS} attempts: {last_error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandOutput, RunnerError};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Runner {
        responses: RefCell<VecDeque<CommandOutput>>,
        calls: RefCell<Vec<Command>>,
        sleeps: RefCell<Vec<Duration>>,
    }

    impl CommandRunner for Runner {
        fn run(&self, command: &Command) -> Result<CommandOutput, RunnerError> {
            self.calls.borrow_mut().push(command.clone());
            Ok(self.responses.borrow_mut().pop_front().expect("script exhausted"))
        }
        fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration);
        }
    }

    fn runner(responses: Vec<CommandOutput>) -> Runner {
        Runner {
            responses: RefCell::new(responses.into()),
            calls: RefCell::new(Vec::new()),
            sleeps: RefCell::new(Vec::new()),
        }
    }

    #[test]
    fn retries_fetch_with_backoff_in_the_requested_repository() {
        let runner = runner(vec![
            CommandOutput::ok("true"),
            CommandOutput::failed(),
            CommandOutput::ok("true"),
            CommandOutput::ok(""),
        ]);
        ensure_full_history(&runner, Some(Path::new("/checkout"))).unwrap();
        assert_eq!(*runner.sleeps.borrow(), [Duration::from_secs(5)]);
        assert_eq!(
            runner.calls.borrow()[3],
            Command::new("git", ["-C", "/checkout", "fetch", "--unshallow", "origin"])
        );
    }

    #[test]
    fn rechecks_history_after_an_uncertain_fetch() {
        let runner = runner(vec![
            CommandOutput::ok("true"),
            CommandOutput::failed(),
            CommandOutput::ok("false"),
        ]);
        ensure_full_history(&runner, None).unwrap();
        assert_eq!(
            runner
                .calls
                .borrow()
                .iter()
                .filter(|cmd| cmd.args[0] == "fetch")
                .count(),
            1
        );
    }

    #[test]
    fn bounds_failed_fetch_attempts() {
        let runner = runner(
            (0..3)
                .flat_map(|_| [CommandOutput::ok("true"), CommandOutput::failed()])
                .collect(),
        );
        let error = ensure_full_history(&runner, None).unwrap_err();
        assert!(error.to_string().contains("after 3 attempts"));
        assert_eq!(
            *runner.sleeps.borrow(),
            [Duration::from_secs(5), Duration::from_secs(10)]
        );
        assert!(runner.responses.borrow().is_empty());
    }
}
