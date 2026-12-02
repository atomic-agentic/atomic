// `@atomic/tsx` — Declarative TSX runtime for Atomic 0.4 agents.

export { run, stream, type RunOptions, type RunResult, type StreamItem } from "./run.tsx";
export { Agent, CodexAgent, useBudget, type AgentProps, type Budget, type CodexAgentProps } from "./agent.tsx";
export { Output, Section, Session, Stable, Tool, Turn, Untrusted } from "./prompt.tsx";
export { Result, Scope, Sequence, step, useAgentState } from "./reconciler.ts";
export {
  IpcHostClient,
  LocalDurableHost,
  NativeHostClient,
  resolveDefaultHost,
  serveHostOverStream,
  spawnAtomicHost,
  type LocalHostOptions,
  type NativeHostBinding,
  type SpawnedRustHost,
} from "./host-bridge.ts";
export type {
  AgentSpec,
  ChatMessage,
  CodexAgentSpec,
  Host,
  HostErrorCode,
  HostEvent,
  JournalEntry,
  JournalId,
  Json,
  LiteAgentSpec,
  ToolCall,
  ToolDefinition,
  TurnPayload,
  TurnRequest,
  Usage,
} from "./protocol.ts";
export { HostError } from "./protocol.ts";
