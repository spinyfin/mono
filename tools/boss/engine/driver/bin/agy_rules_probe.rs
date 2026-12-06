const USAGE: &str = "usage: agy_rules_probe <new absolute evidence directory> [--model <vendor-id>] [--scratch]; \
                     BOSS_AGY_BIN selects the host CLI. --scratch measures a run with no cube \
                     checkout: rules at the working directory's root, no --add-dir";

fn main() -> anyhow::Result<()> {
    let args = boss_engine_driver::agy::probe_capture::ProbeArgs::parse(std::env::args_os().skip(1), true)
        .map_err(|error| anyhow::anyhow!("{USAGE}\n{error}"))?;
    // SAFETY: this binary has not started any threads.
    let runtime = unsafe { boss_engine_driver::agy::probe_isolation::prepare_evidence_dir(&args.directory)? };
    let result = boss_engine_driver::agy::rules_probe::run(&args.directory, &runtime, args.kind, args.model.as_deref());
    runtime.close()?;
    result
}
