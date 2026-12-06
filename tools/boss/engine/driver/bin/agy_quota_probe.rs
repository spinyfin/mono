fn main() -> anyhow::Result<()> {
    let args = boss_engine_driver::agy::probe_capture::ProbeArgs::parse(std::env::args_os().skip(1), false)
        .map_err(|error| anyhow::anyhow!("usage: agy_quota_probe <new absolute evidence directory> [--model <vendor-id>]; BOSS_AGY_BIN selects the host CLI\n{error}"))?;
    // SAFETY: this binary has not started any threads.
    let runtime = unsafe { boss_engine_driver::agy::probe_isolation::prepare_evidence_dir(&args.directory)? };
    let result = boss_engine_driver::agy::quota::probe(&args.directory, args.model.as_deref());
    runtime.close()?;
    println!("{}", result?);
    Ok(())
}
