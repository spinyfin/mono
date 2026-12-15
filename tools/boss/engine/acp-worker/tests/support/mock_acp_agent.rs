//! Hermetic mock ACP v1 agent spawned under `boss-agent-host` by
//! `boss-engine-acp-worker` tests.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout with scripted prompt
//! directives so tests can deterministically exercise:
//! - handshake assertions (`protocolVersion`, `agentInfo.version`,
//!   `sessionCapabilities.close`, `session/new` `_meta.title`, `model` config
//!   option verification/rejection),
//! - single-flight prompt ordering (fails loudly if two `session/prompt` calls
//!   overlap),
//! - mid-turn `session/cancel` interruption (`wait_cancel:<tag>`),
//! - gated mid-turn pause for client-restart takeover (`gate:<path>`),
//! - `stopReason == "max_tokens"` (`max_tokens:<tag>`),
//! - agent-to-client `session/request_permission` callbacks (`permission:<tag>`),
//! - orderly `session/close` acknowledgement and clean exit.

use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Options {
    #[builder(default = 1)]
    protocol_version: u16,
    #[builder(default = "mock-acp-agent".to_owned())]
    agent_name: String,
    agent_version: Option<String>,
    #[builder(default = true)]
    supports_close: bool,
    initial_model: Option<String>,
    #[builder(default)]
    reject_model_set: bool,
    #[builder(default)]
    ignore_model_set: bool,
    transcript_out: Option<PathBuf>,
}

fn parse_args() -> Result<Options, String> {
    let mut opts = Options {
        protocol_version: 1,
        agent_name: "mock-acp-agent".to_owned(),
        agent_version: Some("2.0.0".to_owned()),
        supports_close: true,
        initial_model: None,
        reject_model_set: false,
        ignore_model_set: false,
        transcript_out: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--protocol-version" => {
                let raw = args.next().ok_or("--protocol-version needs a value")?;
                opts.protocol_version = raw.parse().map_err(|_| "invalid --protocol-version")?;
            }
            "--agent-name" => {
                opts.agent_name = args.next().ok_or("--agent-name needs a value")?;
            }
            "--agent-version" => {
                let val = args.next().ok_or("--agent-version needs a value")?;
                opts.agent_version = if val == "none" { None } else { Some(val) };
            }
            "--supports-close" => {
                let val = args.next().ok_or("--supports-close needs a value")?;
                opts.supports_close = val == "true";
            }
            "--initial-model" => {
                opts.initial_model = Some(args.next().ok_or("--initial-model needs a value")?);
            }
            "--reject-model-set" => opts.reject_model_set = true,
            "--ignore-model-set" => opts.ignore_model_set = true,
            "--transcript-out" => {
                opts.transcript_out = Some(PathBuf::from(args.next().ok_or("--transcript-out needs a value")?));
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(opts)
}

fn emit(writer: &Arc<Mutex<std::io::Stdout>>, value: &Value) {
    let mut out = writer.lock().unwrap_or_else(|p| p.into_inner());
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn record_transcript(path: &Option<PathBuf>, value: &Value) {
    let Some(path) = path else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{value}");
    }
}

fn model_config_option(current: &str) -> Value {
    json!([{
        "id": "model",
        "name": "Model",
        "type": "select",
        "currentValue": current,
        "options": [
            {"value": current, "name": current},
            {"value": "target-model-v1", "name": "Target Model"}
        ]
    }])
}

struct ActivePrompt {
    cancel_tx: Option<oneshot::Sender<()>>,
    permission_tx: Option<oneshot::Sender<Value>>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let opts = match parse_args() {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("mock-acp-agent: {err}");
            return ExitCode::from(2);
        }
    };

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(text) if text.trim().is_empty() => continue,
                Ok(text) => {
                    if stdin_tx.send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let mut current_model = opts.initial_model.clone();
    let active_prompt: Arc<Mutex<Option<ActivePrompt>>> = Arc::new(Mutex::new(None));
    let mut next_agent_req_id: i64 = 900;

    while let Some(line) = stdin_rx.recv().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        record_transcript(&opts.transcript_out, &msg);

        // Agent-originated request response (e.g. session/request_permission).
        if msg.get("method").is_none() && msg.get("id").is_some() {
            let mut guard = active_prompt.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = guard.as_mut()
                && let Some(tx) = active.permission_tx.take()
            {
                let _ = tx.send(msg);
            }
            continue;
        }

        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                let mut result = json!({
                    "protocolVersion": opts.protocol_version,
                    "agentCapabilities": {
                        "sessionCapabilities": if opts.supports_close {
                            json!({"close": {}})
                        } else {
                            json!({})
                        }
                    },
                    "authMethods": []
                });
                if let Some(version) = &opts.agent_version {
                    result["agentInfo"] = json!({
                        "name": opts.agent_name,
                        "version": version
                    });
                }
                emit(&stdout, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            "session/new" => {
                let mut result = json!({
                    "sessionId": "sess-mock-1"
                });
                if let Some(model) = &current_model {
                    result["configOptions"] = model_config_option(model);
                }
                emit(&stdout, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            "session/set_config_option" => {
                if opts.reject_model_set {
                    emit(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32602, "message": "model option rejected"}
                        }),
                    );
                } else {
                    if !opts.ignore_model_set
                        && let Some(val) = params.get("value").and_then(Value::as_str)
                    {
                        current_model = Some(val.to_owned());
                    }
                    let model = current_model.as_deref().unwrap_or("unknown");
                    emit(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"configOptions": model_config_option(model)}
                        }),
                    );
                }
            }
            "session/cancel" => {
                let mut guard = active_prompt.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(active) = guard.as_mut()
                    && let Some(tx) = active.cancel_tx.take()
                {
                    let _ = tx.send(());
                }
            }
            "session/close" => {
                emit(&stdout, &json!({"jsonrpc": "2.0", "id": id, "result": {}}));
                return ExitCode::SUCCESS;
            }
            "session/prompt" => {
                let overlap = active_prompt.lock().unwrap_or_else(|p| p.into_inner()).is_some();
                if overlap {
                    emit(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32000, "message": "overlapping session/prompt violates single-flight"}
                        }),
                    );
                    continue;
                }

                let text = params
                    .pointer("/prompt/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let session_id = params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("sess-mock-1")
                    .to_owned();

                if let Some(err_msg) = text.strip_prefix("rpc_error:") {
                    emit(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32603, "message": err_msg}
                        }),
                    );
                    continue;
                }

                if let Some(tag) = text.strip_prefix("max_tokens:") {
                    emit_chunk(&stdout, &session_id, &format!("partial:{tag}"));
                    emit(
                        &stdout,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "max_tokens"}}),
                    );
                    continue;
                }

                if let Some(tag) = text.strip_prefix("wait_cancel:") {
                    let (cancel_tx, cancel_rx) = oneshot::channel();
                    *active_prompt.lock().unwrap_or_else(|p| p.into_inner()) = Some(ActivePrompt {
                        cancel_tx: Some(cancel_tx),
                        permission_tx: None,
                    });
                    emit_chunk(&stdout, &session_id, &format!("working:{tag}"));
                    let stdout_clone = Arc::clone(&stdout);
                    let active_clone = Arc::clone(&active_prompt);
                    tokio::spawn(async move {
                        let _ = cancel_rx.await;
                        *active_clone.lock().unwrap_or_else(|p| p.into_inner()) = None;
                        emit(
                            &stdout_clone,
                            &json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "cancelled"}}),
                        );
                    });
                    continue;
                }

                if let Some(gate_path) = text.strip_prefix("gate:") {
                    let gate = PathBuf::from(gate_path);
                    let (cancel_tx, mut cancel_rx) = oneshot::channel();
                    *active_prompt.lock().unwrap_or_else(|p| p.into_inner()) = Some(ActivePrompt {
                        cancel_tx: Some(cancel_tx),
                        permission_tx: None,
                    });
                    emit_chunk(&stdout, &session_id, "gated");
                    let stdout_clone = Arc::clone(&stdout);
                    let active_clone = Arc::clone(&active_prompt);
                    tokio::spawn(async move {
                        let stop_reason = loop {
                            if gate.exists() {
                                emit_chunk(&stdout_clone, &session_id, "resumed");
                                break "end_turn";
                            }
                            tokio::select! {
                                _ = &mut cancel_rx => break "cancelled",
                                () = tokio::time::sleep(Duration::from_millis(10)) => {}
                            }
                        };
                        *active_clone.lock().unwrap_or_else(|p| p.into_inner()) = None;
                        emit(
                            &stdout_clone,
                            &json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": stop_reason}}),
                        );
                    });
                    continue;
                }

                if let Some(tag) = text.strip_prefix("permission:") {
                    let (perm_tx, perm_rx) = oneshot::channel();
                    *active_prompt.lock().unwrap_or_else(|p| p.into_inner()) = Some(ActivePrompt {
                        cancel_tx: None,
                        permission_tx: Some(perm_tx),
                    });
                    let perm_id = next_agent_req_id;
                    next_agent_req_id += 1;
                    emit(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": perm_id,
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": session_id,
                                "toolCall": {
                                    "toolCallId": format!("call-{tag}"),
                                    "title": "test permission"
                                },
                                "options": [{
                                    "optionId": "allow_once",
                                    "name": "Allow",
                                    "kind": "allow_once"
                                }]
                            }
                        }),
                    );
                    let stdout_clone = Arc::clone(&stdout);
                    let active_clone = Arc::clone(&active_prompt);
                    tokio::spawn(async move {
                        let outcome = perm_rx
                            .await
                            .ok()
                            .and_then(|resp| {
                                resp.pointer("/result/outcome/outcome")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                            .unwrap_or_else(|| "missing".to_owned());
                        emit_chunk(&stdout_clone, &session_id, &format!("perm:{outcome}"));
                        *active_clone.lock().unwrap_or_else(|p| p.into_inner()) = None;
                        emit(
                            &stdout_clone,
                            &json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                        );
                    });
                    continue;
                }

                emit_chunk(&stdout, &session_id, &format!("echo:{text}"));
                emit(
                    &stdout,
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}}),
                );
            }
            _ => {
                if id.is_some() {
                    emit(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": format!("method not found: {method}")}
                        }),
                    );
                }
            }
        }
    }

    ExitCode::SUCCESS
}

fn emit_chunk(stdout: &Arc<Mutex<std::io::Stdout>>, session_id: &str, text: &str) {
    emit(
        stdout,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text}
                }
            }
        }),
    );
}
