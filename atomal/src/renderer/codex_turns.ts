import type {
  CodexAgentSpec,
  JournalEntry,
  Json,
  Key,
  SettlePayload,
  TurnPayload,
  TurnRequest,
} from "../host.ts";
import { keyEquals } from "../keys.ts";
import { sha256Text } from "../digest.ts";

export interface AgentInputs {
  /** Already serialized by the caller. */
  session: string;
  turn: string;
}

export interface AgentPlanState {
  agent: Key;
  /** The same frozen spec is supplied for every turn and retry. */
  spec: CodexAgentSpec;
  maxTurns: number;
  maxTokens?: number;
  inputs: AgentInputs;
  /** Host-written turn entries directly under this agent, in seq order. */
  turns: readonly JournalEntry[];
  /** The requested attempt's key, until its terminal entry is folded. */
  inFlight?: Key;
  /** The check for the latest completed turn. Omitted while the check has no result. */
  until?: true | Json;
  outputOk?: boolean;
  /** The latest completed turn's output after a successful schema parse, when applicable. */
  parsedOutput?: Json;
  lastInputs?: AgentInputs;
  /** The latest attempt's submitted text, when available for an exact retry. */
  lastAttemptInput?: string;
  baseCommit: string;
}

export type TurnReason = "first-turn" | "retry" | "invalid-output" | "until-unmet" | "turn-changed";

export type Plan =
  | {
    kind: "turn";
    request: Omit<TurnRequest, "journal" | "epoch">;
    reason: TurnReason;
    /** Renderer-side metadata until the host protocol carries a frozen configuration ID. */
    codexConfigId: string;
  }
  | { kind: "wait" }
  | { kind: "settle"; payload: SettlePayload };

/** Field order is fixed independently of how the caller constructed the spec. */
export function specHash(spec: CodexAgentSpec): string {
  const fields = [spec.model, spec.worktree, spec.sandbox, spec.instructions, spec.allowHosts ?? []];
  return sha256Text(JSON.stringify(fields));
}

/** Fingerprint the role-tagged message text the renderer supplies for one turn. */
export function rendererContextHash(instructions: string, input: string): string {
  const messages = ["atomal-renderer-context/1", ["developer", instructions], ["user", input]];
  return `sha256:${sha256Text(JSON.stringify(messages))}`;
}

export function planNext(state: AgentPlanState): Plan {
  const { turns, inFlight } = state;
  if (inFlight && !turns.some((entry) => keyEquals(entry.key, inFlight))) return { kind: "wait" };

  const lastAttempt = turns.at(-1);
  let lastStatus: TurnPayload["status"] | undefined;
  let completed: TurnPayload | undefined;
  let spent = 0;
  for (const entry of turns) {
    // The host writes TurnPayload values into the journal's generic JSON payload field.
    const payload = entry.payload as unknown as TurnPayload;
    lastStatus = payload.status;
    spent += payload.usage.inputTokens + payload.usage.outputTokens;
    if (payload.status === "completed") completed = payload;
  }

  const retry = lastStatus === "failed" || lastStatus === "interrupted";
  const turnChanged = state.inputs.turn !== state.lastInputs?.turn;
  let reason: TurnReason | undefined;
  if (retry) reason = "retry";
  else if (!completed) reason = "first-turn";
  else if (state.outputOk === false) reason = "invalid-output";
  else if (state.until !== true) reason = "until-unmet";
  else if (turnChanged) reason = "turn-changed";

  // Each recorded attempt counts against the budget. A successful final turn can use the last slot.
  const outOfBudget = turns.length >= state.maxTurns ||
    (state.maxTokens !== undefined && spent >= state.maxTokens);
  if (reason === undefined || outOfBudget) {
    const output = completed && state.outputOk !== false && state.parsedOutput !== undefined
      ? state.parsedOutput
      : completed?.output ?? null;
    return {
      kind: "settle",
      payload: {
        status: reason === undefined ? "done" : "out-of-budget",
        commit: completed?.commit ?? state.baseCommit,
        output,
      },
    };
  }

  // Match runtime.turnKey's numbering. The initial attempt omits `attempt` (implicitly zero).
  // A failed or interrupted attempt advances only that field, keeping the logical turn number.
  const lastSegment = lastAttempt?.key.at(-1);
  const lastNumber = Number(lastSegment?.id ?? 0);
  const key = [...state.agent, {
    name: "$turn",
    id: String(retry ? lastNumber : lastNumber + 1),
    ...(retry ? { attempt: (lastSegment?.attempt ?? 0) + 1 } : {}),
  }];
  const input = (retry ? state.lastAttemptInput : undefined) ??
    turnInput(state, completed !== undefined, turnChanged);
  const after = completed &&
    { threadId: completed.threadId, turnId: completed.turnId, commit: completed.commit };
  return {
    kind: "turn",
    request: { key, agent: state.spec, input, ...(after === undefined ? {} : { after }) },
    reason,
    codexConfigId: specHash(state.spec),
  };
}

function turnInput(state: AgentPlanState, hasCompletedTurn: boolean, turnChanged: boolean): string {
  if (!hasCompletedTurn) return `Session\n${state.inputs.session}\n\nTurn\n${state.inputs.turn}`;

  const sections: string[] = [];
  if (turnChanged) sections.push(`Turn\n${state.inputs.turn}`);
  if (state.outputOk === false) {
    sections.push("Output\nThe last turn's output did not match the schema.");
  } else if (state.until !== undefined && state.until !== true) {
    const feedback = typeof state.until === "string" ? state.until : JSON.stringify(state.until);
    sections.push(`Until\n${feedback}`);
  }
  return sections.join("\n\n");
}
