//! Cube configuration shared by in-process engine test harnesses.

use std::path::Path;

use boss_engine_runtime::config::{AgentConfig, CubeConfig, RuntimeConfig, WorkConfig};

/// Pin every cube invocation to the fixture's root. Without pinning, a
/// directly started test binary writes to the caller's cube registry.
pub fn isolated_cube(cube: CubeConfig, root: &Path) -> CubeConfig {
    let mut args = vec![
        format!("CUBE_DATA_DIR={}", root.join("cube-data").display()),
        format!("CUBE_CONFIG_DIR={}", root.join("cube-config").display()),
        cube.command,
    ];
    args.extend(cube.args);
    CubeConfig {
        command: "/usr/bin/env".to_owned(),
        args,
    }
}

/// Build a runtime whose cube state stays under `work.cwd`, the fixture's
/// temporary root, including when an explicit agent command is supplied.
/// When no cube resolves, first use fails on a fixture-local missing binary
/// rather than retrying resolution against the caller's environment.
pub fn runtime_config(work: WorkConfig, agent: Option<AgentConfig>) -> RuntimeConfig {
    let mut agent = agent
        .or_else(|| AgentConfig::load_from_env(&work).ok())
        .unwrap_or_else(|| AgentConfig {
            anthropic_api_key: RuntimeConfig::from_parts(work.clone(), None).anthropic_api_key(),
            cube: CubeConfig {
                command: work.cwd.join("cube-unavailable").to_string_lossy().into_owned(),
                args: Vec::new(),
            },
            cwd: work.cwd.clone(),
        });
    agent.cube = isolated_cube(agent.cube, &work.cwd);
    RuntimeConfig::from_parts(work, Some(agent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_cube_overrides_inherited_state_paths() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let work = WorkConfig::builder()
            .cwd(root.path().to_path_buf())
            .db_path(":memory:".into())
            .build();
        let agent = AgentConfig {
            anthropic_api_key: None,
            cwd: root.path().to_path_buf(),
            cube: CubeConfig {
                command: "/bin/sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    r#"printf '%s\n%s' "$CUBE_DATA_DIR" "$CUBE_CONFIG_DIR""#.to_owned(),
                ],
            },
        };
        let runtime = runtime_config(work, Some(agent));
        let cube = &runtime.agent()?.cube;
        let output = std::process::Command::new(&cube.command)
            .args(&cube.args)
            .env("CUBE_DATA_DIR", "/caller/cube-data")
            .env("CUBE_CONFIG_DIR", "/caller/cube-config")
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            format!(
                "{}\n{}",
                root.path().join("cube-data").display(),
                root.path().join("cube-config").display()
            )
        );
        Ok(())
    }
}
