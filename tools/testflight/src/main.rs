use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use testflight::{
    AppStoreConnectCredentials, FinishRequest, NotesRequest, ProcessCommandRunner, UploadRequest, finish,
    generate_notes, upload_ipa,
};

#[derive(Debug, Parser)]
#[command(
    name = "testflight",
    about = "Upload an IPA to App Store Connect and publish TestFlight notes"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print bounded plain-text release notes for a commit range.
    Notes {
        /// Start ref (exclusive lower bound).
        #[arg(long)]
        from: String,
        /// End ref (defaults to HEAD).
        #[arg(long, default_value = "HEAD")]
        to: String,
        /// Include only commits that touch files matching this glob (repeatable).
        #[arg(long = "path", name = "glob")]
        paths: Vec<String>,
        /// GitHub repo slug `owner/name`. Derived from git remote `origin` if omitted.
        #[arg(long = "github-repo")]
        github_repo: Option<String>,
        /// Text to print when the range has no matching commits.
        #[arg(long, default_value = "No changes.")]
        empty_text: String,
        /// Path to the git repository (defaults to the current directory).
        #[arg(long, default_value = ".")]
        git_dir: PathBuf,
    },
    /// Upload a finished IPA with Apple's altool.
    Upload {
        /// Path to the `.ipa`.
        #[arg(long)]
        ipa: PathBuf,
        /// Run Apple's `--validate-app` before uploading.
        #[arg(long)]
        validate: bool,
    },
    /// Wait for the build to appear and write its en-US "What to Test" text.
    Finish {
        /// App Store Connect bundle ID.
        #[arg(long)]
        bundle_id: String,
        /// `CFBundleVersion` Apple stored for this upload.
        #[arg(long)]
        build_number: String,
        /// File whose contents become the en-US notes (capped at 3,500 characters).
        #[arg(long)]
        notes_file: PathBuf,
        /// Exit non-zero unless Apple marks the build `VALID`.
        #[arg(long)]
        wait_valid: bool,
    },
}

fn run(cli: Cli) -> Result<()> {
    let runner = ProcessCommandRunner;
    match cli.command {
        Command::Notes {
            from,
            to,
            paths,
            github_repo,
            empty_text,
            git_dir,
        } => {
            let notes = generate_notes(
                &runner,
                NotesRequest {
                    git_dir: &git_dir,
                    from: &from,
                    to: &to,
                    paths: &paths,
                    github_repo: github_repo.as_deref(),
                    empty_text: &empty_text,
                },
            )?;
            println!("{notes}");
            Ok(())
        }
        Command::Upload { ipa, validate } => {
            let credentials = AppStoreConnectCredentials::from_env()?;
            upload_ipa(&runner, &credentials, UploadRequest { ipa: &ipa, validate })
        }
        Command::Finish {
            bundle_id,
            build_number,
            notes_file,
            wait_valid,
        } => {
            let credentials = AppStoreConnectCredentials::from_env()?;
            let notes = fs::read_to_string(&notes_file)
                .with_context(|| format!("could not read --notes-file {}", notes_file.display()))?;
            finish(
                &runner,
                &credentials,
                FinishRequest::new(&bundle_id, &build_number, &notes, wait_valid),
            )
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
