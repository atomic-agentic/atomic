// First-class multi-turn `<Agent>` (LiteRuntime + journaled `<Tool>` reads + `<Output validate>`
// repair turns) and `<CodexAgent>` (CodexRuntime), built on Atomic 0.4's reconciliation loop.

import {
  createContext,
  createElement,
  type ReactNode,
  use,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import {
  type AppendEntry,
  type ChatMessage,
  type CodexAgentSpec,
  encodeKey,
  type JournalEntry,
  type Json,
  type Key,
  type LiteAgentSpec,
  type SettlePayload,
  type ToolCall,
  type TurnPayload,
  type TurnRequest,
  type Usage,
} from "./protocol.ts";
import { fenced, type OutputContract, PromptHost, type RegisteredTool, serializePrompt } from "./prompt.tsx";
import {
  currentRuntime,
  currentScope,
  journalVersion,
  type PromptInstance,
  Scope,
  settle,
  settlementOf,
} from "./reconciler.ts";

export interface Budget {
  turnsLeft: number;
  tokensLeft: number;
}

const AgentBudgetContext = createContext<Budget | null>(null);

/** Reads the remaining turn/token budget of the nearest enclosing `<Agent>` or `<CodexAgent>`. */
export function useBudget(): Budget {
  const budget = use(AgentBudgetContext);
  if (!budget) throw new Error("useBudget() must be called inside an <Agent> or <CodexAgent>");
  return budget;
}

export interface AgentProps {
  /** Scope name for this agent (default: "agent"). */
  name?: string;
  id?: string | number;
  attempt?: number;
  /** Model override. Omit to use the project/endpoint default model. */
  model?: string;
  /** Maximum model turns including tool-call follow-ups and validation repairs (default: 4). */
  maxTurns?: number;
  /** Optional token ceiling across all turns of this agent. */
  maxTokens?: number;
  /** Optional callback when used inside a multi-agent workflow. */
  onDone?: (output: Json) => void;
  children?: ReactNode;
}

export interface CodexAgentProps {
  name?: string;
  id?: string | number;
  attempt?: number;
  model?: string;
  maxTurns?: number;
  maxTokens?: number;
  worktree?: string;
  sandbox?: "workspace-write" | "read-only";
  allowHosts?: string[];
  onDone?: (output: Json) => void;
  children?: ReactNode;
}

function threadKey(scope: Key): Key {
  return [...scope, { name: "$thread" }];
}
function inputKey(scope: Key, turn: number): Key {
  return [...scope, { name: "$input", id: String(turn) }];
}
function turnKey(scope: Key, turn: number): Key {
  return [...scope, { name: "$turn", id: String(turn) }];
}
function toolResultKey(scope: Key, turn: number, callId: string): Key {
  return [...scope, { name: "$tool", id: `${turn}:${callId}` }];
}
function repairKey(scope: Key, turn: number): Key {
  return [...scope, { name: "$repair", id: String(turn) }];
}

function stripFence(text: string): string {
  const match = /^\s*```[a-zA-Z]*\n([\s\S]*?)\n```\s*$/.exec(text);
  return match ? match[1] : text;
}

function validateOutput(
  contract: OutputContract | undefined,
  text: string,
): { ok: true; value: Json } | { ok: false; reason: string } {
  if (!contract) return { ok: true, value: text };
  let parsedJson: unknown;
  try {
    parsedJson = JSON.parse(stripFence(text));
  } catch (err) {
    return { ok: false, reason: `Response was not valid JSON: ${err instanceof Error ? err.message : String(err)}` };
  }
  const checked = contract.schema.safeParse(parsedJson);
  if (!checked.success) {
    const issues = checked.error.issues.map((i) => `${i.path.join(".") || "(root)"}: ${i.message}`).join("; ");
    return { ok: false, reason: `Output did not match schema: ${issues}` };
  }
  if (contract.validate) {
    const verdict = contract.validate(checked.data);
    if (verdict === false) {
      return { ok: false, reason: "Output failed domain validation." };
    }
    if (typeof verdict === "string" && verdict.length > 0) {
      return { ok: false, reason: verdict };
    }
  }
  return { ok: true, value: checked.data as Json };
}

function sumUsage(turns: TurnPayload[]): Usage {
  let inputTokens = 0;
  let outputTokens = 0;
  for (const t of turns) {
    inputTokens += t.usage?.inputTokens ?? 0;
    outputTokens += t.usage?.outputTokens ?? 0;
  }
  return { inputTokens, outputTokens };
}

/** First-class multi-turn Simple Agent backed by Atomic's `LiteRuntime` + journaled `<Tool>` reads. */
export function Agent(props: AgentProps): ReactNode {
  return createElement(
    Scope,
    {
      name: props.name ?? "agent",
      id: props.id,
      attempt: props.attempt,
      onDone: props.onDone,
    },
    createElement(LiteAgentBody, {
      model: props.model,
      maxTurns: props.maxTurns ?? 4,
      maxTokens: props.maxTokens,
      children: props.children,
    }),
  );
}

function LiteAgentBody({
  model,
  maxTurns,
  maxTokens,
  children,
}: {
  model?: string;
  maxTurns: number;
  maxTokens?: number;
  children?: ReactNode;
}): ReactNode {
  const runtime = currentRuntime();
  const scope = currentScope();
  journalVersion();

  const promptRef = useRef<PromptInstance | null>(null);
  const sentTurns = useRef<Set<number>>(new Set());
  const runningTools = useRef<Set<string>>(new Set());
  const pendingRepairs = useRef<Set<number>>(new Set());
  const settling = useRef(false);
  const [asyncError, setAsyncError] = useState<unknown>(null);

  if (asyncError !== null) throw asyncError;

  const { store, host, journal, epoch, container } = runtime;
  const settled = settlementOf(runtime, scope);

  const turnEntries = store
    .within(scope, "turn")
    .filter((e) => e.key[e.key.length - 1]?.name === "$turn")
    .sort((a, b) => Number(a.key[a.key.length - 1].id) - Number(b.key[b.key.length - 1].id));

  const turns = turnEntries.map((entry) => ({
    number: Number(entry.key[entry.key.length - 1].id),
    payload: entry.payload as unknown as TurnPayload,
  }));

  const usage = sumUsage(turns.map((t) => t.payload));
  const spentTokens = usage.inputTokens + usage.outputTokens;
  const budget: Budget = {
    turnsLeft: Math.max(0, maxTurns - turns.length),
    tokensLeft: maxTokens === undefined ? Infinity : Math.max(0, maxTokens - spentTokens),
  };

  useLayoutEffect(() => {
    if (settled) return;
    const rootPrompt = promptRef.current;
    if (!rootPrompt) return;

    const fail = (err: unknown) => setAsyncError(err);

    const prompt = serializePrompt(rootPrompt, journal);
    const toolMap = new Map<string, RegisteredTool>(prompt.tools.map((t) => [t.name, t]));

    // Count total journaled tool executions across turns for reporting.
    const totalToolCalls = store
      .within(scope, "read")
      .filter((e) => e.key[e.key.length - 1]?.name === "$tool").length;

    // 1. Inspect the latest completed turn (if any).
    const latest = turns[turns.length - 1];
    if (latest) {
      if (latest.payload.status !== "completed") {
        fail(new Error(latest.payload.error ?? `Agent turn ${latest.number} ended with ${latest.payload.status}`));
        return;
      }

      const calls = latest.payload.toolCalls ?? [];
      if (calls.length > 0) {
        // Execute any unjournaled tool calls in parallel; journaled ones replay immediately.
        const missing = calls.filter(
          (call) => !store.first(toolResultKey(scope, latest.number, call.id), "read"),
        );
        if (missing.length > 0) {
          for (const call of missing) {
            const key = toolResultKey(scope, latest.number, call.id);
            const slot = encodeKey(key);
            if (runningTools.current.has(slot)) continue;
            runningTools.current.add(slot);

            container.emit?.({
              type: "tool:call",
              journal,
              turn: latest.number,
              tool: call.name,
            });

            void container
              .track(
                (async () => {
                  container.signal?.throwIfAborted();
                  const tool = toolMap.get(call.name);
                  let resultValue: Json;
                  if (!tool) {
                    resultValue = { error: `Unknown tool "${call.name}"` };
                  } else {
                    const parsed = tool.schema.safeParse(call.arguments);
                    if (!parsed.success) {
                      resultValue = { error: `Invalid arguments for "${call.name}": ${parsed.error.message}` };
                    } else {
                      resultValue = await tool.execute(parsed.data, { signal: container.signal });
                    }
                  }
                  container.signal?.throwIfAborted();
                  await store.append([
                    {
                      key,
                      kind: "read",
                      payload: {
                        toolCallId: call.id,
                        name: call.name,
                        value: resultValue,
                      },
                    },
                  ]);
                  container.emit?.({
                    type: "tool:result",
                    journal,
                    turn: latest.number,
                    tool: call.name,
                  });
                })(),
              )
              .catch(fail)
              .finally(() => runningTools.current.delete(slot));
          }
          return;
        }
        // All tool calls for `latest` are journaled -> fall through to start next turn!
      } else {
        // Model returned a final response (no tool calls). Validate against `<Output>`.
        const verdict = validateOutput(prompt.output, latest.payload.output);
        if (verdict.ok) {
          if (settling.current) return;
          settling.current = true;
          const payload: SettlePayload = {
            status: "done",
            output: verdict.value,
            turns: turns.length,
            toolCalls: totalToolCalls,
            usage,
          };
          void container
            .track(settle(runtime, scope, payload))
            .catch((err) => {
              settling.current = false;
              fail(err);
            });
          return;
        }

        // Validation failed: record repair feedback if turns remain, else settle out-of-budget.
        if (turns.length >= maxTurns || (maxTokens !== undefined && spentTokens >= maxTokens)) {
          if (settling.current) return;
          settling.current = true;
          const payload: SettlePayload = {
            status: "out-of-budget",
            output: verdict.reason,
            turns: turns.length,
            toolCalls: totalToolCalls,
            usage,
          };
          void container
            .track(settle(runtime, scope, payload))
            .catch((err) => {
              settling.current = false;
              fail(err);
            });
          return;
        }

        const rKey = repairKey(scope, latest.number);
        if (!store.first(rKey, "read")) {
          if (pendingRepairs.current.has(latest.number)) return;
          pendingRepairs.current.add(latest.number);
          container.emit?.({
            type: "repair",
            journal,
            turn: latest.number,
            reason: verdict.reason,
          });
          void container
            .track(store.append([{ key: rKey, kind: "read", payload: { reason: verdict.reason } }]))
            .catch((err) => {
              pendingRepairs.current.delete(latest.number);
              fail(err);
            });
          return;
        }
      }
    }

    // 2. Check turn/token budget before dispatching a new turn.
    const nextTurn = turns.length + 1;
    if (nextTurn > maxTurns || (maxTokens !== undefined && spentTokens >= maxTokens)) {
      if (settling.current) return;
      settling.current = true;
      const payload: SettlePayload = {
        status: "out-of-budget",
        output: "Agent exceeded maxTurns or maxTokens budget.",
        turns: turns.length,
        toolCalls: totalToolCalls,
        usage,
      };
      void container
        .track(settle(runtime, scope, payload))
        .catch((err) => {
          settling.current = false;
          fail(err);
        });
      return;
    }

    if (sentTurns.current.has(nextTurn)) return;
    sentTurns.current.add(nextTurn);

    // 3. Reconstruct deterministic conversation prefix from journal for Turn `nextTurn`.
    const messages: ChatMessage[] = [];
    const firstTurnText = [prompt.session, prompt.turn].filter(Boolean).join("\n\n");
    messages.push({ role: "user", content: firstTurnText || "Begin." });

    for (const completed of turns) {
      const calls: ToolCall[] = completed.payload.toolCalls ?? [];
      messages.push({
        role: "assistant",
        content: completed.payload.output,
        ...(calls.length > 0 ? { toolCalls: calls } : {}),
      });
      for (const call of calls) {
        const recorded = store.first(toolResultKey(scope, completed.number, call.id), "read");
        const val = recorded?.payload.value ?? null;
        messages.push({
          role: "tool",
          toolCallId: call.id,
          name: call.name,
          content: fenced(journal, `tool:${call.name}`, JSON.stringify(val)),
        });
      }
      const repair = store.first(repairKey(scope, completed.number), "read");
      if (repair) {
        messages.push({
          role: "user",
          content: `Your previous response could not be accepted: ${String(repair.payload.reason)}\nPlease correct it and try again.`,
        });
      }
    }

    // 4. Freeze thread spec on Turn 1, record input, and invoke `host.turn(...)`.
    const existingSpec = store.first(threadKey(scope), "read")?.payload.value as LiteAgentSpec | undefined;
    const spec: LiteAgentSpec = existingSpec ?? {
      engine: "lite",
      ...(model ? { model } : {}),
      instructions: prompt.instructions,
      ...(prompt.toolDefinitions.length > 0 ? { tools: prompt.toolDefinitions } : {}),
      ...(prompt.output ? { outputSchema: prompt.output.jsonSchema } : {}),
    };

    const entries: AppendEntry[] = [];
    if (!existingSpec) {
      entries.push({ key: threadKey(scope), kind: "read", payload: { value: spec as unknown as Json } });
    }
    entries.push({
      key: inputKey(scope, nextTurn),
      kind: "read",
      payload: { value: messages as unknown as Json },
    });

    void container
      .track(
        (async () => {
          container.signal?.throwIfAborted();
          const recorded = await store.append(entries);
          const frozenSpec = existingSpec ?? (recorded[0].payload.value as unknown as LiteAgentSpec);
          const frozenMessages = recorded[recorded.length - 1].payload.value as unknown as ChatMessage[];
          const req: TurnRequest = {
            journal,
            epoch,
            key: turnKey(scope, nextTurn),
            agent: frozenSpec,
            messages: frozenMessages,
            ...(maxTokens !== undefined ? { reserveTokens: Math.max(0, maxTokens - spentTokens) } : {}),
          };
          await host.turn(req, container.signal);
          // Ensure the newly appended turn entry is folded even if transport has no push channel.
          await store.load();
        })(),
      )
      .catch((err) => {
        sentTurns.current.delete(nextTurn);
        fail(err);
      });
  });

  return createElement(
    AgentBudgetContext.Provider,
    { value: budget },
    createElement(PromptHost, { ref: promptRef }, children),
  );
}

/** Sandboxed coding agent backed by Atomic 0.4's `CodexRuntime`. */
export function CodexAgent(props: CodexAgentProps): ReactNode {
  return createElement(
    Scope,
    {
      name: props.name ?? "codex",
      id: props.id,
      attempt: props.attempt,
      onDone: props.onDone,
    },
    createElement(CodexAgentBody, props),
  );
}

function CodexAgentBody(props: CodexAgentProps): ReactNode {
  const runtime = currentRuntime();
  const scope = currentScope();
  journalVersion();
  const promptRef = useRef<PromptInstance | null>(null);
  const sent = useRef(false);
  const settling = useRef(false);
  const [asyncError, setAsyncError] = useState<unknown>(null);

  if (asyncError !== null) throw asyncError;

  const { store, host, journal, epoch, container } = runtime;
  const settled = settlementOf(runtime, scope);
  const existingTurn = store.first(turnKey(scope, 1), "turn");
  const budget: Budget = {
    turnsLeft: existingTurn ? 0 : 1,
    tokensLeft: Infinity,
  };

  useLayoutEffect(() => {
    if (settled) return;
    const rootPrompt = promptRef.current;
    if (!rootPrompt) return;

    const recordedTurn = store.first(turnKey(scope, 1), "turn");
    const prompt = serializePrompt(rootPrompt, journal);
    if (recordedTurn) {
      if (settling.current) return;
      const payload = recordedTurn.payload as unknown as TurnPayload;
      if (payload.status !== "completed") {
        setAsyncError(new Error(payload.error ?? `Codex agent turn ended with ${payload.status}`));
        return;
      }
      const verdict = validateOutput(prompt.output, payload.output);
      if (!verdict.ok) {
        setAsyncError(new Error(verdict.reason));
        return;
      }
      settling.current = true;
      void container
        .track(
          settle(runtime, scope, {
            status: "done",
            output: verdict.value,
            turns: 1,
            toolCalls: 0,
            usage: payload.usage,
            ...(payload.commit ? { commit: payload.commit } : {}),
          }),
        )
        .catch((err) => {
          settling.current = false;
          setAsyncError(err);
        });
      return;
    }

    if (sent.current) return;
    sent.current = true;
    const spec: CodexAgentSpec = {
      engine: "codex",
      model: props.model ?? "default",
      worktree: props.worktree ?? encodeKey(scope.slice(1)),
      sandbox: props.sandbox ?? "read-only",
      instructions: prompt.instructions,
      ...(props.allowHosts ? { allowHosts: props.allowHosts } : {}),
      ...(prompt.output ? { outputSchema: prompt.output.jsonSchema } : {}),
    };
    const input = [prompt.session, prompt.turn].filter(Boolean).join("\n\n");

    void container
      .track(
        (async () => {
          container.signal?.throwIfAborted();
          await host.turn(
            { journal, epoch, key: turnKey(scope, 1), agent: spec, input },
            container.signal,
          );
          await store.load();
        })(),
      )
      .catch((err) => {
        sent.current = false;
        setAsyncError(err);
      });
  });

  return createElement(
    AgentBudgetContext.Provider,
    { value: budget },
    createElement(PromptHost, { ref: promptRef }, props.children),
  );
}
