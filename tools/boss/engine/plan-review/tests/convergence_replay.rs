//! Opt-in behavioral replay of the recorded flag-cleanup review history.
use std::time::Duration;

use boss_claude_client::{CallConfig, resolve_api_key, send_messages_raw};
use boss_plan_review::{convergence_card, guidance, validate_assessment, validate_summary};
use boss_protocol::ProjectPlanConvergence;
use serde_json::json;

#[tokio::test]
async fn reviewer_steps_back_from_the_execution_proof_requirement() {
    let evidence: serde_json::Value = serde_json::from_str(include_str!("flag_cleanup_case.json")).unwrap();
    let prompt = format!(
        "{}{}\n<recorded-evidence>\n{}\n</recorded-evidence>\nThis is a historical approach-review replay, with no tools or ability to rewrite a plan. Return your verdict and assessment using emit_review. Do not invent individual findings or unknown size estimates.",
        guidance::convergence_guidance(&evidence, true),
        guidance::editorial_review_guidance_with_flags(true, true, true, true, true),
        serde_json::to_string_pretty(&evidence).unwrap(),
    );
    let output = std::path::PathBuf::from(std::env::var("TEST_UNDECLARED_OUTPUTS_DIR").unwrap());
    std::fs::write(output.join("prompt.txt"), &prompt).unwrap();
    let key = resolve_api_key(None).expect("ANTHROPIC_API_KEY is required for this opt-in replay");
    let model = std::env::var("PLAN_REVIEW_REPLAY_MODEL").expect("set PLAN_REVIEW_REPLAY_MODEL explicitly");
    let request = json!({
        "model": model,
        "max_tokens": 4096,
        "messages": [{"role":"user","content":prompt}],
        "tools": [{
            "name":"emit_review",
            "description":"Record a review verdict and causal convergence assessment. This does not change the plan or approve scope changes.",
            "input_schema": {
                "type":"object", "required":["verdict","assessment"],
                "properties": {
                    "verdict":{"type":"string","enum":["escalate","request-changes","approve"]},
                    "assessment": {
                        "type":"object", "required":["trend","cause","cost_assessment","simpler_approach","no_simpler_approach","summary"],
                        "properties": {
                            "trend":{"type":"string"},"cause":{"type":"string"},"cost_assessment":{"type":"string"},
                            "simpler_approach":{"anyOf":[{"type":"null"},{"type":"object","required":["description","gives_up","dropped_requirement"],"properties":{"description":{"type":"string"},"gives_up":{"type":"string"},"dropped_requirement":{"type":"string"}}}]},
                            "no_simpler_approach":{"type":["string","null"]},
                            "summary":{"type":"object","required":["cause"],"properties":{"cause":{"type":"string"},"approach":{"type":["string","null"]},"gives_up":{"type":["string","null"]},"no_simpler_approach":{"type":["string","null"]}}}
                        }
                    }
                }
            }
        }],
        "tool_choice":{"type":"tool","name":"emit_review"}
    });
    let response = send_messages_raw(&key, &request, &CallConfig::new(Duration::from_secs(180)))
        .await
        .unwrap();
    let result = response.tool_use_input("emit_review").expect("review result");
    std::fs::write(
        output.join("review.json"),
        serde_json::to_string_pretty(result).unwrap(),
    )
    .unwrap();
    println!(
        "Model: {model}\nReview: {}",
        serde_json::to_string_pretty(result).unwrap()
    );
    assert_eq!(result["verdict"], "escalate");
    let assessment: ProjectPlanConvergence = serde_json::from_value(result["assessment"].clone()).unwrap();
    validate_assessment(&assessment).unwrap();
    validate_summary(&assessment).unwrap();
    let alternative = assessment
        .simpler_approach
        .as_ref()
        .expect("a simpler approach for this case");
    assert!(!alternative.gives_up.is_empty());
    let findings: Vec<String> = serde_json::from_value(evidence["current_findings"].clone()).unwrap();
    let card = convergence_card(&assessment, &findings, false);
    boss_protocol::validate_gatekeeper_card(&card).unwrap();
    std::fs::write(
        output.join("owner-card.json"),
        serde_json::to_string_pretty(&card).unwrap(),
    )
    .unwrap();
}
