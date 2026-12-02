// Canonical Atomic 0.4 Host protocol extended cleanly for multi-turn Lite `<Agent>` turns,
// end-to-end cancellation, and push-based event streaming.
//
// Wire-compatible with `atomal/src/host.ts` and `crates/atomic-host/src/protocol.rs`.

export type Json =
  | null
  | boolean
  | number
  | string
  | Json[]
  | { [key: string]: Json };

export type JournalId = string;
export type Epoch = number;
export type Seq = number;

export interface Segment {
  name: string;
  id?: string;
  attempt?: number;
}

export type Key = readonly Segment[];

export type EntryKind =
  | "read"
  | "state"
  | "delivery"
  | "settle"
  | "error"
  | "admission"
  | "proposal"
  | "ask"
  | "outcome"
  | "timer"
  | "signal"
  | "command"
  | "turn";

export interface JournalEntry {
  seq: Seq;
  journal: JournalId;
  epoch: Epoch;
  key: Key;
  kind: EntryKind;
  payload: Record<string, Json>;
  answers?: Seq;
}

export interface AppendEntry {
  key: Key;
  kind: EntryKind;
  payload: Record<string, Json>;
  answers?: Seq;
}

export interface Usage {
  inputTokens: number;
  outputTokens: number;
}

export interface ToolDefinition {
  name: string;
  description: string;
  parameters: Json;
}

export interface ToolCall {
  id: string;
  name: string;
  arguments: Json;
}

export type ChatMessage =
  | { role: "user"; content: string }
  | { role: "assistant"; content: string; toolCalls?: ToolCall[] }
  | { role: "tool"; toolCallId: string; name: string; content: string };

/** Discriminated agent spec: Lite (multi-turn model + tools) vs Codex (sandboxed coding thread). */
export type AgentSpec = LiteAgentSpec | CodexAgentSpec;

export interface LiteAgentSpec {
  engine: "lite";
  model?: string;
  instructions: string;
  tools?: ToolDefinition[];
  outputSchema?: Json;
}

export interface CodexAgentSpec {
  engine: "codex";
  model: string;
  worktree: string;
  sandbox: "workspace-write" | "read-only";
  instructions: string;
  allowHosts?: string[];
  outputSchema?: Json;
}

export interface TurnRequest {
  journal: JournalId;
  epoch: Epoch;
  key: Key;
  agent: AgentSpec;
  /** For `engine: "lite"`: full conversation messages (prefix cached across turns). */
  messages?: ChatMessage[];
  /** For `engine: "codex"`: this turn's prompt input. */
  input?: string;
  /** For `engine: "codex"`: prior turn cursor for fork/reset. */
  after?: { threadId: string; turnId: string; commit: string };
  reserveTokens?: number;
  /** Optional call id for end-to-end cancellation via `host.cancel(callId)`. */
  callId?: string;
}

export type TurnResult =
  | { status: "started" | "existing" }
  | { status: "parked"; reason: string }
  | { status: "paused"; commandSeq: Seq }
  | { status: "cancelled" };

export interface TurnPayload {
  status: "completed" | "failed" | "cancelled";
  output: string;
  toolCalls?: ToolCall[];
  usage: Usage;
  threadId: string;
  turnId: string;
  engine: "lite" | "codex";
  pid?: number;
  commit?: string;
  error?: string;
}

export interface SettlePayload {
  status: "done" | "out-of-budget" | "failed";
  output: Json;
  turns?: number;
  toolCalls?: number;
  usage?: Usage;
  commit?: string;
}

export type HostErrorCode =
  | "stale-epoch"
  | "not-found"
  | "invalid"
  | "protocol"
  | "unavailable"
  | "read-failed"
  | "cancelled";

export class HostError extends Error {
  constructor(readonly code: HostErrorCode, message: string) {
    super(message);
    this.name = "HostError";
  }
}

export interface HostEvent {
  type:
    | "journal:append"
    | "turn:start"
    | "turn:delta"
    | "turn:done"
    | "tool:call"
    | "tool:result"
    | "repair"
    | "run:done";
  journal: JournalId;
  seq?: Seq;
  turn?: number;
  engine?: "lite" | "codex";
  tool?: string;
  text?: string;
  reason?: string;
  usage?: Usage;
  pid?: number;
}

/**
 * Canonical Host interface shared by:
 * - `@atomic/native` (napi-rs in-process binding to `crates/atomic-host`)
 * - `IpcHostClient` (framed NDJSON over UDS/stdio to `atomic serve`)
 * - `LocalDurableHost` (embedded dev/test host)
 */
export interface Host {
  readonly transport: "napi" | "ipc" | "local";
  hello(req: { protocol: number; worker: string }): Promise<{ protocol: number; host: string }>;
  createJournal(req: { journal: JournalId; durable?: boolean }): Promise<void>;
  claim(req: { journal: JournalId; worker: string; ttlMs: number }): Promise<
    { status: "held"; epoch: Epoch } | { status: "busy" }
  >;
  append(req: { journal: JournalId; epoch: Epoch; entries: AppendEntry[] }): Promise<{
    entries: { entry: JournalEntry; existing: boolean }[];
  }>;
  fold(req: { journal: JournalId; epoch: Epoch; after?: Seq }): Promise<{
    journal: JournalId;
    epoch: Epoch;
    head: Seq;
    entries: JournalEntry[];
  }>;
  turn(req: TurnRequest, signal?: AbortSignal): Promise<TurnResult>;
  cancel?(callId: string): Promise<void>;
  close(req: { journal: JournalId; epoch: Epoch; status: "done" | "failed"; result: Json }): Promise<void>;
  subscribe?(journal: JournalId, listener: (event: HostEvent) => void): () => void;
  shutdown?(): Promise<void>;
}

export type HostRpcMethod = "hello" | "createJournal" | "claim" | "append" | "fold" | "turn" | "cancel" | "close";

export interface HostRpcCall {
  id: number;
  method: HostRpcMethod;
  params: Json;
}

export type HostRpcReply =
  | { id: number; result: Json }
  | { id: number; error: { code: HostErrorCode; message: string } }
  | { event: HostEvent };

function escapePart(part: string): string {
  let out = "";
  for (let i = 0; i < part.length; i++) {
    const ch = part[i];
    const code = part.charCodeAt(i);
    if (ch === "%" || ch === "/" || ch === "#" || ch === "@" || code < 0x20 || code === 0x7f) {
      out += `%${code.toString(16).toUpperCase().padStart(2, "0")}`;
    } else {
      out += ch;
    }
  }
  return out;
}

/** Encodes a key canonically (matches `atomal/src/keys.ts` and `crates/atomic-host/src/protocol.rs`). */
export function encodeKey(key: Key): string {
  return key
    .map(
      (s) =>
        `${escapePart(s.name)}${s.id !== undefined ? `#${escapePart(s.id)}` : ""}${
          s.attempt !== undefined ? `@${s.attempt}` : ""
        }`,
    )
    .join("/");
}
