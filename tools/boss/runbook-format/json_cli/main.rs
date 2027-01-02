//! Prints a runbook file, parsed by `boss-runbook-format`, as JSON. Reading the
//! file happens here so that the library never does.

use std::{env, fs, process::ExitCode};

fn main() -> ExitCode {
    match run() {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<String, String> {
    let mut args = env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        return Err("usage: boss-runbook-json <runbook.md>".into());
    };
    let path = std::path::PathBuf::from(path);
    let source = fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let runbook = boss_runbook_format::parse(&source).map_err(|diagnostics| {
        diagnostics
            .iter()
            .map(|d| format!("{}:{}: {}: {}", path.display(), d.line, d.code, d.message))
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    serde_json::to_string(&runbook).map_err(|e| e.to_string())
}
