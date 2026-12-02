// SPDX-License-Identifier: Apache-2.0
//! Canonical wire types matching `packages/atomic-tsx/src/protocol.ts` and `atomal/src/host.ts`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One segment of a canonical Atomic journal key.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    /// Segment name (scope, read, or reserved `$...` marker).
    pub name: String,
    /// Optional identifier distinguishing sibling scopes or turns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Optional retry attempt number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u64>,
}

/// Canonical path of segments addressing a scope or entry inside a journal.
pub type Key = Vec<Segment>;

fn escape_segment_part(part: &str) -> String {
    let mut out = String::with_capacity(part.len());
    for ch in part.chars() {
        let code = ch as u32;
        if matches!(ch, '%' | '/' | '#' | '@') || code < 0x20 || code == 0x7f {
            use std::fmt::Write as _;
            let _ = write!(out, "%{code:02X}");
        } else {
            out.push(ch);
        }
    }
    out
}

/// Encodes a key canonically (matches `atomal/src/keys.ts`).
pub fn encode_key(key: &[Segment]) -> String {
    key.iter()
        .map(|s| {
            let mut out = escape_segment_part(&s.name);
            if let Some(id) = &s.id {
                out.push('#');
                out.push_str(&escape_segment_part(id));
            }
            if let Some(attempt) = s.attempt {
                out.push('@');
                out.push_str(&attempt.to_string());
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Entry submitted by the TSX renderer for durable append.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppendEntry {
    /// Key under which the entry is recorded.
    pub key: Key,
    /// Entry kind (`read`, `state`, `delivery`, `settle`, `turn`, etc.).
    pub kind: String,
    /// Structured JSON payload.
    pub payload: Value,
    /// Sequence number answered by a `delivery` entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answers: Option<u64>,
}

/// Token usage reported by a model turn.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// Prompt / input tokens consumed.
    pub input_tokens: u64,
    /// Completion / output tokens generated.
    pub output_tokens: u64,
}

/// Read-only tool schema declared by `<Tool>` in TSX.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    /// Tool function name.
    pub name: String,
    /// Human-readable description shown to the model.
    pub description: String,
    /// JSON Schema for the tool's arguments.
    pub parameters: Value,
}

/// Tool call requested by a model turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    /// Provider call id correlating the tool response.
    pub id: String,
    /// Invoked tool name.
    pub name: String,
    /// Decoded JSON arguments for the tool.
    pub arguments: Value,
}

/// One message in a multi-turn Lite agent conversation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum ChatMessage {
    /// User message (initial session/turn input or validation repair feedback).
    User {
        /// Message text.
        content: String,
    },
    /// Assistant reply, optionally requesting one or more tool calls.
    Assistant {
        /// Assistant text content (may be empty when emitting only tool calls).
        content: String,
        /// Tool calls emitted by the assistant on this turn.
        #[serde(default, rename = "toolCalls", skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    /// Journaled tool result returned to the model.
    Tool {
        /// Call id matching the assistant's `ToolCall::id`.
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        /// Tool name.
        name: String,
        /// Fenced tool output serialized as text.
        content: String,
    },
}

/// Discriminated specification for Lite vs Codex agent turns.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "engine", rename_all = "camelCase")]
pub enum AgentSpec {
    /// Multi-turn Lite model call with optional read tools and structured output schema.
    #[serde(rename_all = "camelCase")]
    Lite {
        /// Optional model override.
        model: Option<String>,
        /// Frozen system instructions (`<Stable>` + trusted `<Session>` + `<Output>` format).
        instructions: String,
        /// Sorted read-only tool definitions.
        #[serde(default)]
        tools: Vec<ToolDefinition>,
        /// Optional JSON Schema for structured decoding when no tools are attached.
        output_schema: Option<Value>,
    },
    /// Sandboxed Codex coding turn.
    #[serde(rename_all = "camelCase")]
    Codex {
        /// Model name.
        model: String,
        /// Worktree name.
        worktree: String,
        /// Sandbox mode (`read-only` or `workspace-write`).
        sandbox: String,
        /// Frozen thread instructions.
        instructions: String,
        /// Optional allowlisted network hosts.
        #[serde(default)]
        allow_hosts: Vec<String>,
        /// Optional JSON Schema for structured output.
        output_schema: Option<Value>,
    },
}

/// Request to execute one model turn and commit its result to the journal.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnRequest {
    /// Target journal id.
    pub journal: String,
    /// Caller's claim epoch.
    pub epoch: i64,
    /// Turn key (`[scope, $turn#n]`).
    pub key: Key,
    /// Frozen agent specification.
    pub agent: AgentSpec,
    /// Conversation messages for Lite turns.
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    /// Turn prompt input for Codex turns.
    pub input: Option<String>,
    /// Optional token cap for this turn.
    pub reserve_tokens: Option<u64>,
    /// Optional caller-assigned call id for immediate cancellation via `cancel`.
    pub call_id: Option<String>,
}

/// Push event emitted by `AtomicHost` for live streaming and push-driven journal folding.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostEvent {
    /// Event kind (`journal:append`, `turn:start`, `turn:done`, etc.).
    #[serde(rename = "type")]
    pub kind: String,
    /// Journal id the event belongs to.
    pub journal: String,
    /// Newly committed sequence number for `journal:append` events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// 1-based turn number for turn lifecycle events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    /// Execution engine (`lite` or `codex`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Token usage reported on `turn:done`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// OS process id of the host executing the event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// Inbound NDJSON RPC frame from a TSX runtime client.
#[derive(Debug, Deserialize)]
pub struct HostRpcCall {
    /// Request correlation id.
    pub id: u64,
    /// Host RPC method name.
    pub method: String,
    /// JSON parameters object.
    pub params: Value,
}

/// Outbound NDJSON frame: either an RPC response or an asynchronous push event.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum HostRpcReply {
    /// Successful RPC result.
    Result {
        /// Request correlation id.
        id: u64,
        /// Serialized result payload.
        result: Value,
    },
    /// Classified Host error.
    Error {
        /// Request correlation id.
        id: u64,
        /// Error payload.
        error: HostErrorWire,
    },
    /// Asynchronous push event.
    Event {
        /// Emitted event.
        event: HostEvent,
    },
}

/// Wire error matching `HostError` in `atomal/src/host.ts` and `packages/atomic-tsx/src/protocol.ts`.
#[derive(Debug, Serialize)]
pub struct HostErrorWire {
    /// Machine-readable error code (`stale-epoch`, `not-found`, `invalid`, `protocol`, `unavailable`, `cancelled`).
    pub code: &'static str,
    /// Human-readable error detail.
    pub message: String,
}
