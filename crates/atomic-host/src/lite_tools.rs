// SPDX-License-Identifier: Apache-2.0
//! Multi-turn tool-calling Lite HTTP client with pooled connections and cancellation.

use crate::protocol::{ChatMessage, ToolCall, ToolDefinition, Usage};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::env;
use std::net::IpAddr;
use tokio_util::sync::CancellationToken;

const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const ERROR_EXCERPT_CHARS: usize = 400;

/// Resolved OpenAI-compatible model endpoint for Lite turns.
pub struct LiteEndpoint {
    /// Base URL (e.g. `https://api.openai.com/v1` or `http://127.0.0.1:13305/api/v1`).
    pub base_url: String,
    /// Default model identifier.
    pub model: String,
    /// Optional bearer token.
    pub api_key: Option<String>,
}

/// Output and telemetry produced by one Lite turn.
pub struct LiteTurnReply {
    /// Final assistant text content (empty when emitting only tool calls).
    pub output: String,
    /// Tool calls requested by the model.
    pub tool_calls: Vec<ToolCall>,
    /// Provider token usage.
    pub usage: Usage,
    /// Provider response/thread identifier.
    pub thread_id: String,
    /// Provider turn identifier.
    pub turn_id: String,
}

fn wire_messages(instructions: &str, messages: &[ChatMessage]) -> Vec<Value> {
    let mut out = Vec::with_capacity(messages.len() + 1);
    if !instructions.trim().is_empty() {
        out.push(json!({ "role": "system", "content": instructions }));
    }
    for msg in messages {
        match msg {
            ChatMessage::User { content } => {
                out.push(json!({ "role": "user", "content": content }));
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                let mut obj = json!({
                    "role": "assistant",
                    "content": if content.is_empty() { Value::Null } else { json!(content) }
                });
                if !tool_calls.is_empty() {
                    obj["tool_calls"] = json!(
                        tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments.to_string(),
                                    }
                                })
                            })
                            .collect::<Vec<_>>()
                    );
                }
                out.push(obj);
            }
            ChatMessage::Tool {
                tool_call_id,
                name,
                content,
            } => {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "name": name,
                    "content": content,
                }));
            }
        }
    }
    out
}

fn random_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("generate random turn id: {e}"))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn is_loopback_host(host: &str) -> bool {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    stripped.eq_ignore_ascii_case("localhost")
        || stripped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn validate_endpoint_url(url_str: &str, has_bearer: bool) -> Result<()> {
    let parsed = url::Url::parse(url_str).context("parse lite model endpoint URL")?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed
                .host_str()
                .context("lite model endpoint URL is missing a host")?;
            if has_bearer && !is_loopback_host(host) {
                bail!(
                    "refusing to send bearer token over plaintext http:// to non-loopback host {host}"
                );
            }
            Ok(())
        }
        other => bail!("unsupported lite model endpoint scheme: {other}"),
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > MAX_RESPONSE_BYTES as u64
    {
        bail!("lite model response exceeds {MAX_RESPONSE_BYTES} byte limit");
    }
    let mut body = Vec::new();
    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => bail!("turn cancelled while reading model response"),
            chunk = response.chunk() => chunk.context("read lite model response chunk")?,
        };
        let Some(chunk) = next else {
            break;
        };
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            bail!("lite model response exceeds {MAX_RESPONSE_BYTES} byte limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Executes one schema-constrained and/or tool-calling Lite turn using a pooled HTTP client.
#[allow(clippy::too_many_arguments)]
pub async fn execute_lite_turn(
    client: &reqwest::Client,
    endpoint: &LiteEndpoint,
    model_override: Option<&str>,
    instructions: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    output_schema: Option<&Value>,
    max_tokens: Option<u64>,
    cancel: CancellationToken,
) -> Result<LiteTurnReply> {
    let registry = atomic_schema::registry::Registry::new();
    let mut tool_validators = BTreeMap::new();
    for tool in tools {
        ensure!(
            tool_validators
                .insert(
                    tool.name.as_str(),
                    registry
                        .validator_for(&tool.parameters)
                        .with_context(|| format!("invalid JSON Schema for tool {}", tool.name))?,
                )
                .is_none(),
            "duplicate tool declaration: {}",
            tool.name
        );
    }
    let output_validator = match output_schema {
        Some(schema) => Some(
            registry
                .validator_for(schema)
                .context("invalid output JSON Schema")?,
        ),
        None => None,
    };

    let model = model_override
        .filter(|m| !m.is_empty() && *m != "default")
        .unwrap_or(&endpoint.model);

    let base = endpoint.base_url.trim_end_matches('/');
    let url = format!("{base}/chat/completions");

    let key = endpoint
        .api_key
        .clone()
        .or_else(|| env::var("ATOMIC_MODEL_API_KEY").ok())
        .filter(|secret| !secret.is_empty());
    validate_endpoint_url(&url, key.is_some())?;

    let mut body = json!({
        "model": model,
        "messages": wire_messages(instructions, messages),
    });

    if !tools.is_empty() {
        body["tools"] = json!(
            tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect::<Vec<_>>()
        );
    }

    // Only enforce `response_format: json_schema` when no tools are attached:
    // llama.cpp and other OpenAI-compatible servers reject combining tool and JSON grammars.
    if tools.is_empty()
        && let Some(schema) = output_schema
    {
        body["response_format"] = json!({
            "type": "json_schema",
            "json_schema": {
                "name": "output",
                "strict": true,
                "schema": schema,
            }
        });
    }

    if let Some(limit) = max_tokens {
        body["max_tokens"] = json!(limit);
    }

    let mut req = client.post(&url).json(&body);
    if let Some(secret) = key {
        req = req.bearer_auth(secret);
    }

    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("turn cancelled by caller"),
        res = req.send() => res.context("send lite model request")?,
    };

    let status = response.status();
    let raw_body = read_bounded_body(response, &cancel).await?;

    if !status.is_success() {
        let raw_text = String::from_utf8_lossy(&raw_body);
        let safe_excerpt = atomic_redact::redact::excerpt(&raw_text, ERROR_EXCERPT_CHARS);
        bail!("model endpoint returned HTTP {status}: {safe_excerpt}");
    }

    let payload: Value = serde_json::from_slice(&raw_body).context("decode lite model response")?;

    let message = payload
        .pointer("/choices/0/message")
        .context("model response missing choices[0].message")?;

    let output = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (idx, call) in calls.iter().enumerate() {
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .context("tool call missing function.name")?
                .to_owned();
            let validator = tool_validators
                .get(name.as_str())
                .with_context(|| format!("model requested unknown tool {name}"))?;
            let raw_args = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .with_context(|| format!("tool call {name} missing string function.arguments"))?;
            let arguments: Value =
                serde_json::from_str(raw_args).context("parse tool call arguments JSON")?;
            validator
                .validate(&arguments)
                .map_err(|err| anyhow::anyhow!("invalid arguments for tool {name}: {err}"))?;
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("call_{}", idx + 1));
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
    }

    if tool_calls.is_empty()
        && let Some(validator) = &output_validator
    {
        let parsed: Value =
            serde_json::from_str(&output).context("parse model output JSON against schema")?;
        validator
            .validate(&parsed)
            .map_err(|err| anyhow::anyhow!("model output failed JSON Schema validation: {err}"))?;
    }

    let usage = Usage {
        input_tokens: payload
            .pointer("/usage/prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: payload
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    };

    let id = match payload.get("id").and_then(Value::as_str) {
        Some(existing) => existing.to_owned(),
        None => random_id()?,
    };

    Ok(LiteTurnReply {
        output,
        tool_calls,
        usage,
        thread_id: id.clone(),
        turn_id: id,
    })
}
