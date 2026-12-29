//! `bossctl dispatch openrouter-concurrency`: read or set the largest number of
//! concurrent OpenRouter workers.

use anyhow::{Context, Result};
use boss_protocol::{FrontendRequest, OpenRouterMaxWorkersSetting};

use super::traffic_split;

pub(crate) fn maximum_line(setting: &OpenRouterMaxWorkersSetting) -> String {
    format!(
        "OpenRouter maximum workers: {} (settable 1-{})",
        setting.max_workers, setting.upper_bound
    )
}

fn render(setting: &OpenRouterMaxWorkersSetting, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(setting)?);
    }
    Ok(format!(
        "{}\nWork over the maximum waits. Lowering it stops no running worker.",
        maximum_line(setting)
    ))
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    // The engine owns the bounds, so an out-of-range value is sent and refused there.
    let request = match set {
        Some(max_workers) => FrontendRequest::SetOpenRouterMaxWorkers { max_workers },
        None => FrontendRequest::GetDriverTrafficSplit,
    };
    let view = traffic_split::request(socket_path, request).await?;
    let setting = view
        .routing
        .openrouter_max_workers
        .context("the running engine does not report an OpenRouter maximum; update the engine")?;
    println!("{}", render(&setting, json)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_maximum_and_its_bounds() {
        let setting = OpenRouterMaxWorkersSetting {
            max_workers: 3,
            upper_bound: 8,
        };
        let text = render(&setting, false).unwrap();
        assert!(text.contains("maximum workers: 3 (settable 1-8)"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&setting, true).unwrap()).unwrap();
        assert_eq!(json["max_workers"], 3);
        assert_eq!(json["upper_bound"], 8);
    }
}
