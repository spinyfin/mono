//! `bossctl dispatch openrouter-concurrency` and
//! `bossctl dispatch openrouter-ergo-concurrency`: read or set the largest
//! number of concurrent OpenRouter workers for DeepSeek or Ergo.

use anyhow::{Context, Result};
use boss_protocol::{FrontendRequest, OpenRouterMaxWorkersSetting};

use super::traffic_split;

pub(crate) fn maximum_line(label: &str, setting: &OpenRouterMaxWorkersSetting) -> String {
    match setting.occupancy {
        Some(occupancy) => format!(
            "{label} maximum workers: {} ({occupancy} in use; settable 1-{})",
            setting.max_workers, setting.upper_bound
        ),
        None => format!(
            "{label} maximum workers: {} (settable 1-{})",
            setting.max_workers, setting.upper_bound
        ),
    }
}

fn render(label: &str, setting: &OpenRouterMaxWorkersSetting, overflow: bool, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(setting)?);
    }
    let note = if overflow {
        "Unpinned work over the maximum overflows to other eligible drivers. Lowering it stops no running worker."
    } else {
        "Work over the maximum waits. Lowering it stops no running worker."
    };
    Ok(format!("{}\n{note}", maximum_line(label, setting)))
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
        .context("the running engine does not report an OpenRouter DeepSeek maximum; update the engine")?;
    println!("{}", render("OpenRouter DeepSeek", &setting, false, json)?);
    Ok(())
}

pub(crate) async fn run_ergo(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    // The engine owns the bounds, so an out-of-range value is sent and refused there.
    let request = match set {
        Some(max_workers) => FrontendRequest::SetOpenRouterErgoMaxWorkers { max_workers },
        None => FrontendRequest::GetDriverTrafficSplit,
    };
    let view = traffic_split::request(socket_path, request).await?;
    let setting = view
        .routing
        .openrouter_ergo_max_workers
        .context("the running engine does not report an OpenRouter Ergo maximum; update the engine")?;
    println!("{}", render("OpenRouter Ergo", &setting, true, json)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_maximum_occupancy_and_bounds() {
        let setting = OpenRouterMaxWorkersSetting {
            max_workers: 3,
            upper_bound: 8,
            occupancy: Some(1),
        };
        let text = render("OpenRouter DeepSeek", &setting, false, false).unwrap();
        assert!(text.contains("maximum workers: 3 (1 in use; settable 1-8)"), "{text}");
        assert!(text.contains("Work over the maximum waits."), "{text}");
        let ergo = render("OpenRouter Ergo", &setting, true, false).unwrap();
        assert!(
            ergo.contains("OpenRouter Ergo maximum workers: 3 (1 in use; settable 1-8)"),
            "{ergo}"
        );
        assert!(ergo.contains("overflows to other eligible drivers"), "{ergo}");
        let json: serde_json::Value =
            serde_json::from_str(&render("OpenRouter Ergo", &setting, true, true).unwrap()).unwrap();
        assert_eq!(json["max_workers"], 3);
        assert_eq!(json["upper_bound"], 8);
        assert_eq!(json["occupancy"], 1);
    }
}
