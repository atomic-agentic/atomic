// Local OpenAI-compatible Lite engine mirroring `crates/atomic-host/src/lite_tools.rs`.
// Used by `LocalDurableHost` in dev/test environments when `@atomic/native` is not loaded.

import process from "node:process";
import type { ChatMessage, Json, LiteAgentSpec, ToolCall, Usage } from "./protocol.ts";

export interface LiteEndpoint {
  baseUrl: string;
  model: string;
  apiKey?: string;
}

export interface LiteTurnResponse {
  output: string;
  toolCalls: ToolCall[];
  usage: Usage;
  threadId: string;
  turnId: string;
}

export function resolveEndpoint(explicit?: Partial<LiteEndpoint>): LiteEndpoint {
  const baseUrl = explicit?.baseUrl ?? process.env.ATOMIC_MODEL_BASE_URL;
  const model = explicit?.model ?? process.env.ATOMIC_MODEL;
  const apiKey = explicit?.apiKey ?? process.env.ATOMIC_MODEL_API_KEY;
  if (!baseUrl) {
    throw new Error("Missing model endpoint: set ATOMIC_MODEL_BASE_URL or pass endpoint.baseUrl");
  }
  if (!model) {
    throw new Error("Missing model name: set ATOMIC_MODEL or pass endpoint.model");
  }
  return { baseUrl: baseUrl.replace(/\/+$/, ""), model, apiKey };
}

function toWireMessages(instructions: string, messages: ChatMessage[]): unknown[] {
  const wire: unknown[] = [];
  if (instructions.trim().length > 0) {
    wire.push({ role: "system", content: instructions });
  }
  for (const msg of messages) {
    if (msg.role === "user") {
      wire.push({ role: "user", content: msg.content });
    } else if (msg.role === "assistant") {
      const entry: Record<string, unknown> = { role: "assistant", content: msg.content || null };
      if (msg.toolCalls && msg.toolCalls.length > 0) {
        entry.tool_calls = msg.toolCalls.map((tc) => ({
          id: tc.id,
          type: "function",
          function: { name: tc.name, arguments: JSON.stringify(tc.arguments) },
        }));
      }
      wire.push(entry);
    } else if (msg.role === "tool") {
      wire.push({
        role: "tool",
        tool_call_id: msg.toolCallId,
        name: msg.name,
        content: msg.content,
      });
    }
  }
  return wire;
}

export async function runLiteTurn(
  spec: LiteAgentSpec,
  messages: ChatMessage[],
  endpoint: LiteEndpoint,
  signal?: AbortSignal,
  maxTokens?: number,
): Promise<LiteTurnResponse> {
  const model = spec.model && spec.model !== "default" ? spec.model : endpoint.model;
  const body: Record<string, unknown> = {
    model,
    messages: toWireMessages(spec.instructions, messages),
  };

  const hasTools = Boolean(spec.tools && spec.tools.length > 0);
  const declaredTools = new Set((spec.tools ?? []).map((t) => t.name));
  if (hasTools) {
    body.tools = spec.tools!.map((t) => ({
      type: "function",
      function: {
        name: t.name,
        description: t.description,
        parameters: t.parameters,
      },
    }));
  }

  // Only enforce grammar-level `response_format: json_schema` when no tools are attached:
  // llama.cpp / OpenAI-compatible servers reject combining tool-call grammars with json_schema.
  // When tools are present, `<Output>`'s schema instructions + Zod validation/repair enforce structure.
  if (spec.outputSchema && !hasTools) {
    body.response_format = {
      type: "json_schema",
      json_schema: {
        name: "output",
        strict: true,
        schema: spec.outputSchema,
      },
    };
  }

  if (maxTokens !== undefined) {
    body.max_tokens = maxTokens;
  }

  const headers: Record<string, string> = { "Content-Type": "application/json" };
  if (endpoint.apiKey) headers.Authorization = `Bearer ${endpoint.apiKey}`;

  const response = await fetch(`${endpoint.baseUrl}/chat/completions`, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    signal,
    redirect: "error",
  });

  if (!response.ok) {
    const detail = await response.text().catch(() => "");
    throw new Error(`Model endpoint returned HTTP ${response.status}${detail ? `: ${detail}` : ""}`);
  }

  const payload = await response.json() as {
    id?: string;
    choices?: Array<{
      message?: {
        content?: string | null;
        tool_calls?: Array<{
          id?: string;
          function?: { name?: string; arguments?: string };
        }>;
      };
    }>;
    usage?: { prompt_tokens?: number; completion_tokens?: number };
  };

  const message = payload.choices?.[0]?.message;
  if (!message) {
    throw new Error("Model response contained no choices[0].message");
  }

  const toolCalls: ToolCall[] = (message.tool_calls ?? []).map((call, idx) => {
    const name = call.function?.name;
    if (!name) throw new Error("Tool call missing function.name");
    if (!declaredTools.has(name)) {
      throw new Error(`Model requested unknown tool "${name}"`);
    }
    const rawArgs = call.function?.arguments;
    if (typeof rawArgs !== "string") {
      throw new Error(`Tool call "${name}" missing string function.arguments`);
    }
    let args: Json;
    try {
      args = JSON.parse(rawArgs) as Json;
    } catch {
      throw new Error(`Tool call "${name}" returned invalid JSON arguments`);
    }
    return {
      id: call.id || `call_${idx + 1}`,
      name,
      arguments: args,
    };
  });

  const id = payload.id || crypto.randomUUID();
  return {
    output: typeof message.content === "string" ? message.content : "",
    toolCalls,
    usage: {
      inputTokens: payload.usage?.prompt_tokens ?? 0,
      outputTokens: payload.usage?.completion_tokens ?? 0,
    },
    threadId: id,
    turnId: id,
  };
}
