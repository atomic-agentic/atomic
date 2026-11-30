// `<CodexAgent>`: a coding agent whose model step is one whole Codex turn.
//
// One agent is one scope: named by `name`, or, with no name, the scope it is rendered in (a
// container's child takes its scope from its `key`). Everything the agent knows is read from the
// journal under that scope:
//
// - `[agent, $thread]` (`read`): the frozen `CodexAgentSpec`, recorded with the first turn request.
//   Its instructions (Stable and trusted Session content) never change after the thread starts.
// - `[agent, $input#n@a]` (`read`): what the renderer sent for turn `n`, attempt `a`, recorded
//   before the host is asked for the turn: the turn's input, the `Turn` content it carried, and the
//   checkpoint it starts from. A retry sends exactly this input again, and a recovered agent finds a
//   request with no `turn` entry yet and asks the host again under the same key (the host answers
//   with the turn it already holds).
// - `[agent, $turn#n@a]` (`turn`): the host's record of the turn, arriving through `fold`.
// - `[agent, $until#n, ...]`: the reads of the `until` check for completed turn `n`. The check
//   renders inside that scope, so `shell`, `files` and `step` inside `until` are keyed by the turn
//   without the author naming it, and each turn's check is a new read.
// - `[agent, $settle]` (`settle`): `{ status, output: { status, output, commit }, commit }`. The
//   inner object is what `onDone` receives, and what a scope with no `onDone` passes up.
//
// The planner (`planNext`) decides; this component only gathers its inputs and acts on its plan from
// the commit phase (a layout effect), never from render. A hidden agent (a settled scope, or one
// whose subtree suspended again) runs no layout effect and starts nothing. A scope or an ancestor
// with a recorded `cancel`, or a `pause` not followed by a `resume`, starts nothing either.

import {
  createContext,
  createElement,
  type ReactNode,
  use,
  useLayoutEffect,
  useRef,
  useSyncExternalStore,
} from "react";
import {
  type AppendEntry,
  type CodexAgentSpec,
  type CommandPayload,
  HostError,
  type JournalEntry,
  type Json,
  type Key,
  type Seq,
  type SettlePayload,
  type TurnPayload,
  type TurnRequest,
} from "../host.ts";
import { encodeKey } from "../keys.ts";
import { type AgentPlanState, planNext, rendererContextHash } from "./codex_turns.ts";
import type { PromptInstance } from "./host_config.ts";
import type { JournalStore } from "./journal_store.ts";
import { type OutputSchema, PromptHost, serializePrompt } from "./prompt.tsx";
import {
  currentRuntime,
  currentScope,
  journalVersion,
  type Runtime,
  ScopeContext,
  ScopePath,
} from "./runtime.ts";
import { ScopeNode, scopeSegment, settle, settlementOf, useFailure } from "./scope.tsx";

/** What an agent settles with, and what its `onDone` receives. A type, so it is assignable to `Json`. */
export type AgentOutput = {
  status: "done" | "out-of-budget";
  /** The parsed `<Output>` value, or the last completed turn's final message, or null. */
  output: Json;
  /** The commit recorded after the last completed turn. Omitted when no turn completed. */
  commit?: string;
};

export interface CodexAgentProps {
  /** Required unless the agent is a direct child of a container, which names it by its key. */
  name?: string;
  id?: string | number;
  attempt?: number;
  /** Accepted; not used yet. */
  role?: string;
  model: string;
  maxTurns: number;
  maxTokens?: number;
  /** A worktree name inside the bead. Default: the agent's scope path, so no two agents share one by accident. */
  worktree?: string;
  sandbox?: CodexAgentSpec["sandbox"];
  allowHosts?: string[];
  /** A function of reads that returns `true`, or a value to show the agent next turn. */
  until?: () => Json;
  onDone?: (out: AgentOutput) => void;
  children?: ReactNode;
}

// ---------------------------------------------------------------------------------------------------
// Keys

/** The frozen spec of an agent's thread. */
export function threadKey(agent: Key): Key {
  return [...agent, { name: "$thread" }];
}

/** The input record of the turn attempt `turn` names: same id and attempt, name `$input`. */
export function inputKey(turn: Key): Key {
  return [...turn.slice(0, -1), { ...turn[turn.length - 1], name: "$input" }];
}

function turnKeyOf(input: Key): Key {
  return [...input.slice(0, -1), { ...input[input.length - 1], name: "$turn" }];
}

/** The scope the `until` check for completed turn `turn` reads in. */
export function untilScope(agent: Key, turn: number): Key {
  return [...agent, { name: "$until", id: String(turn) }];
}

// ---------------------------------------------------------------------------------------------------
// What the journal holds for one agent

interface InputRecord {
  input: string;
  /** Fingerprint of the recorded renderer messages. Older journals omit it. */
  contextHash?: string;
  /** The `Turn` content this attempt carried, to tell whether it changed since. */
  turn: string;
  after?: TurnRequest["after"];
  /** Null means no reservation was requested. Only older records omit the field. */
  reserveTokens?: number | null;
}

interface AgentView {
  /** Host-written turn entries, in seq order. */
  turns: readonly JournalEntry[];
  spec?: CodexAgentSpec;
  /** The input record of each attempt, by its turn key. */
  records: Map<string, InputRecord>;
  /** The latest completed turn, and its number. */
  completed?: { number: number; payload: TurnPayload };
  /** A recorded request whose turn entry has not arrived. */
  inFlight?: { key: Key; record: InputRecord };
}

function lastName(entry: JournalEntry): string {
  return entry.key[entry.key.length - 1].name;
}

function viewOf(store: JournalStore, agent: Key): AgentView {
  const turns = store.within(agent, "turn").filter((e) => lastName(e) === "$turn");
  const records = new Map<string, InputRecord>();
  let inFlight: AgentView["inFlight"];
  const recorded = new Set(turns.map((t) => encodeKey(t.key)));
  for (const entry of store.within(agent, "read")) {
    if (lastName(entry) !== "$input") continue;
    const key = turnKeyOf(entry.key);
    const record = (entry.payload as { value: unknown }).value as InputRecord;
    records.set(encodeKey(key), record);
    if (!recorded.has(encodeKey(key))) inFlight = { key, record };
  }
  let completed: AgentView["completed"];
  for (const entry of turns) {
    const payload = entry.payload as unknown as TurnPayload;
    if (payload.status === "completed") {
      completed = { number: Number(entry.key[entry.key.length - 1].id), payload };
    }
  }
  const thread = store.first(threadKey(agent), "read");
  const spec = thread === undefined
    ? undefined
    : (thread.payload as { value: unknown }).value as CodexAgentSpec;
  return {
    turns,
    records,
    ...(spec === undefined ? {} : { spec }),
    ...(completed === undefined ? {} : { completed }),
    ...(inFlight === undefined ? {} : { inFlight }),
  };
}

/** True when a cancel, or a pause with no later resume, is recorded for the agent or a scope above it. */
export function stopped(store: JournalStore, agent: Key): boolean {
  for (let i = 1; i <= agent.length; i++) {
    let paused = false;
    for (const entry of store.entries(agent.slice(0, i), "command")) {
      const { command } = entry.payload as unknown as CommandPayload;
      if (command === "cancel") return true;
      if (command === "pause") paused = true;
      if (command === "resume") paused = false;
    }
    if (paused) return true;
  }
  return false;
}

// ---------------------------------------------------------------------------------------------------
// The budget

interface AgentFrame {
  scope: Key;
  maxTurns: number;
  maxTokens?: number;
}

const AgentContext = createContext<AgentFrame | null>(null);

export interface Budget {
  /** Turn attempts left: every recorded attempt, interrupted or failed ones included, uses a slot. */
  turnsLeft: number;
  /** Tokens left under `maxTokens`, or `Infinity` without one. */
  tokensLeft: number;
}

/** The budget of the nearest agent above the calling component, from its recorded turns. */
export function useBudget(): Budget {
  const frame = use(AgentContext);
  if (frame === null) throw new Error("useBudget() reads the nearest agent; call it inside one");
  const { store } = currentRuntime();
  journalVersion();
  const turns = store.within(frame.scope, "turn").filter((e) => lastName(e) === "$turn");
  let spent = 0;
  for (const entry of turns) {
    const { usage } = entry.payload as unknown as TurnPayload;
    spent += usage.inputTokens + usage.outputTokens;
  }
  return {
    turnsLeft: Math.max(0, frame.maxTurns - turns.length),
    tokensLeft: frame.maxTokens === undefined ? Infinity : Math.max(0, frame.maxTokens - spent),
  };
}

// ---------------------------------------------------------------------------------------------------
// The component

/** One coding agent: a scope, a Codex thread, and turns until `until` passes or the budget runs out. */
export function CodexAgent(props: CodexAgentProps): ReactNode {
  const parent = currentScope();
  if (props.name === undefined) {
    // A container's child: the container made the scope and owns the callbacks.
    if (props.id !== undefined || props.attempt !== undefined) {
      throw new TypeError("<CodexAgent> takes an id or an attempt only with a name");
    }
    return createElement(AgentBody, { ...props, scope: parent });
  }
  const scope = [...parent, scopeSegment(props.name, props.id, props.attempt)];
  const { onDone } = props;
  return createElement(ScopeNode, {
    key: encodeKey(scope),
    scope,
    parent,
    onDone: onDone === undefined ? undefined : (output: Json) => onDone(output as unknown as AgentOutput),
    passUp: onDone === undefined,
  }, createElement(AgentBody, { ...props, scope }));
}

type BodyProps = CodexAgentProps & { scope: Key };

function AgentBody(props: BodyProps): ReactNode {
  const runtime = currentRuntime();
  journalVersion();
  const view = viewOf(runtime.store, props.scope);
  // Always the same element types, so the agent's prompt does not remount when the turn moves on.
  const turn = view.completed?.number ?? 0;
  return createElement(
    ScopePath,
    { segment: untilScope(props.scope, turn).at(-1)! },
    createElement(UntilCheck, { ...props, view }),
  );
}

/** Evaluates `until` for the latest completed turn inside its `$until` scope, then renders the agent. */
function UntilCheck(props: BodyProps & { view: AgentView }): ReactNode {
  const { until, view, scope } = props;
  const untilValue: Json = view.completed === undefined || until === undefined ? true : until();
  return createElement(
    ScopeContext.Provider,
    { value: scope },
    createElement(AgentCore, { ...props, untilValue }),
  );
}

// Request state is local to a root. Recovery starts empty and asks the host again using the
// recorded input and key. A paused reply waits for its blocking command to appear in the fold.
class TurnRequests {
  readonly sent = new Set<string>();
  readonly paused = new Map<string, Seq>();
  #version = 0;
  readonly #listeners = new Set<() => void>();

  version = (): number => this.#version;

  subscribe = (listener: () => void): () => void => {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  };

  wake(): void {
    this.#version++;
    for (const listener of this.#listeners) listener();
  }
}

const requestsByStore = new WeakMap<JournalStore, TurnRequests>();

function requestsFor(store: JournalStore): TurnRequests {
  let requests = requestsByStore.get(store);
  if (requests === undefined) {
    requests = new TurnRequests();
    requestsByStore.set(store, requests);
  }
  return requests;
}

function observedPause(store: JournalStore, scope: Key, commandSeq: Seq): boolean {
  for (let i = 1; i <= scope.length; i++) {
    if (
      store.entries(scope.slice(0, i), "command").some((entry) =>
        entry.seq === commandSeq && (entry.payload as unknown as CommandPayload).command === "pause"
      )
    ) return true;
  }
  return false;
}

function beginRequest(store: JournalStore, scope: Key, requests: TurnRequests, text: string): boolean {
  if (requests.sent.has(text)) return false;
  const pause = requests.paused.get(text);
  if (pause !== undefined && !observedPause(store, scope, pause)) return false;
  requests.paused.delete(text);
  requests.sent.add(text);
  return true;
}

function AgentCore(props: BodyProps & { view: AgentView; untilValue: Json }): ReactNode {
  const { scope, maxTurns, maxTokens, children } = props;
  const runtime = currentRuntime();
  journalVersion();
  const requests = requestsFor(runtime.store);
  useSyncExternalStore(requests.subscribe, requests.version);
  const root = useRef<PromptInstance | null>(null);
  const [fail, rethrow] = useFailure();

  // No dependencies: every commit of the agent is a chance to act. Layout effects do not run while
  // the agent is hidden, so a hidden agent starts nothing.
  useLayoutEffect(() => {
    try {
      act(runtime, props, root.current, requests, fail);
    } catch (error) {
      fail(error);
    }
  });

  rethrow();
  return createElement(
    AgentContext.Provider,
    { value: { scope, maxTurns, ...(maxTokens === undefined ? {} : { maxTokens }) } },
    createElement(PromptHost, { ref: root }, children),
  );
}

function act(
  runtime: Runtime,
  props: BodyProps & { view: AgentView; untilValue: Json },
  root: PromptInstance | null,
  requests: TurnRequests,
  fail: (error: unknown) => void,
): void {
  const { scope, view } = props;
  const { store } = runtime;
  if (root === null || root.hidden) return;
  if (settlementOf(runtime, scope) !== undefined || stopped(store, scope)) return;
  const done = requests.sent;

  // A request recorded before a crash, or by another render, whose turn has not arrived.
  if (view.inFlight !== undefined) {
    const text = encodeKey(view.inFlight.key);
    if (view.spec === undefined || !beginRequest(store, scope, requests, text)) return;
    send(runtime, view.inFlight.key, view.spec, view.inFlight.record, props.maxTokens, view, requests).catch(
      (error) => {
        done.delete(text);
        fail(error);
      },
    );
    return;
  }

  const prompt = serializePrompt(root, runtime.journal);
  const spec: CodexAgentSpec = view.spec ?? {
    model: props.model,
    worktree: props.worktree ?? encodeKey(scope.slice(1)),
    sandbox: props.sandbox ?? "workspace-write",
    instructions: prompt.instructions,
    ...(props.allowHosts === undefined ? {} : { allowHosts: [...props.allowHosts] }),
  };
  const last = view.turns.at(-1);
  const lastRecord = last === undefined ? undefined : view.records.get(encodeKey(last.key));
  const firstBase = (view.turns[0]?.payload as unknown as TurnPayload | undefined)?.baseCommit;
  const state: AgentPlanState = {
    agent: scope,
    spec,
    maxTurns: props.maxTurns,
    ...(props.maxTokens === undefined ? {} : { maxTokens: props.maxTokens }),
    inputs: { session: prompt.session, turn: prompt.turn },
    turns: view.turns,
    ...(view.completed === undefined ? {} : { until: props.untilValue }),
    ...parseOutput(prompt.schema, view.completed?.payload.output),
    ...(lastRecord === undefined ? {} : {
      lastInputs: { session: prompt.session, turn: lastRecord.turn },
      lastAttemptInput: lastRecord.input,
    }),
    baseCommit: firstBase ?? "",
  };
  const plan = planNext(state);
  if (plan.kind === "wait") return;

  if (plan.kind === "settle") {
    const text = encodeKey(scope) + " $settle";
    if (done.has(text)) return;
    done.add(text);
    const { status, output } = plan.payload;
    const commit = plan.payload.commit === "" ? undefined : plan.payload.commit;
    const out: AgentOutput = {
      status: status as AgentOutput["status"],
      output,
      ...(commit ? { commit } : {}),
    };
    const payload: SettlePayload = { status, output: { ...out }, ...(commit ? { commit } : {}) };
    settle(runtime, scope, payload).catch((error) => {
      done.delete(text);
      fail(error);
    });
    return;
  }

  const { key, input, after } = plan.request;
  const text = encodeKey(key);
  if (!beginRequest(store, scope, requests, text)) return;
  const record: InputRecord = {
    input,
    contextHash: rendererContextHash(spec.instructions, input),
    turn: prompt.turn,
    ...(after === undefined ? {} : { after }),
    reserveTokens: tokenReservation(props.maxTokens, view.turns) ?? null,
  };
  const entries: AppendEntry[] = [];
  if (view.spec === undefined) {
    entries.push({ key: threadKey(scope), kind: "read", payload: { value: { ...spec } } });
  }
  entries.push({ key: inputKey(key), kind: "read", payload: { value: { ...record } } });
  store.append(entries).then((recorded) => {
    // On a repeat the host hands back what it recorded first: send that, not what this render made.
    const frozen = view.spec ?? (recorded[0].payload as { value: unknown }).value as CodexAgentSpec;
    const sentRecord = (recorded[recorded.length - 1].payload as { value: unknown }).value as InputRecord;
    return send(runtime, key, frozen, sentRecord, props.maxTokens, view, requests);
  }).catch((error) => {
    done.delete(text);
    fail(error);
  });
}

function tokenReservation(maxTokens: number | undefined, turns: readonly JournalEntry[]): number | undefined {
  if (maxTokens === undefined) return undefined;
  let spent = 0;
  for (const entry of turns) {
    const { usage } = entry.payload as unknown as TurnPayload;
    spent += usage.inputTokens + usage.outputTokens;
  }
  return Math.max(0, maxTokens - spent);
}

async function send(
  runtime: Runtime,
  key: Key,
  agent: CodexAgentSpec,
  record: InputRecord,
  maxTokens: number | undefined,
  view: AgentView,
  requests: TurnRequests,
): Promise<void> {
  const { store } = runtime;
  const scope = key.slice(0, -1);
  const text = encodeKey(key);
  if (store.first(key, "turn") !== undefined) return;
  // The input append reply can arrive after a pause or cancel has already been folded.
  if (stopped(store, scope)) {
    requests.sent.delete(text);
    return;
  }
  if (
    record.contextHash !== undefined &&
    record.contextHash !== rendererContextHash(agent.instructions, record.input)
  ) throw new HostError("invalid", `Renderer context fingerprint does not match the frozen turn ${text}`);
  const reservation = record.reserveTokens === undefined
    ? tokenReservation(maxTokens, view.turns)
    : record.reserveTokens;
  const request: TurnRequest = {
    journal: runtime.journal,
    epoch: runtime.epoch,
    key,
    agent,
    input: record.input,
    ...(record.after === undefined ? {} : { after: record.after }),
    ...(reservation == null ? {} : { reserveTokens: reservation }),
  };
  try {
    const result = await runtime.host.turn(request);
    // Started, existing, parked and cancelled requests keep their same-key latch. Only a
    // paused reply can be re-armed in this root, once the renderer has seen its command.
    if (result.status === "paused") {
      requests.paused.set(text, result.commandSeq);
      requests.sent.delete(text);
      // A resume can fold before the pause reply arrives. It will not produce another store update.
      if (observedPause(store, scope, result.commandSeq) && !stopped(store, scope)) requests.wake();
    }
  } catch (error) {
    // A host result can be folded while the acknowledgement is still in flight.
    if (
      error instanceof HostError && error.code === "unavailable" &&
      runtime.store.first(key, "turn") !== undefined
    ) return;
    throw error;
  }
}

/** Parses the latest completed turn's final message with the agent's `<Output>` schema. */
function parseOutput(
  schema: OutputSchema | undefined,
  text: string | undefined,
): { outputOk?: boolean; parsedOutput?: Json } {
  if (schema === undefined || text === undefined) return {};
  let value: unknown;
  try {
    value = JSON.parse(stripFence(text));
  } catch {
    return { outputOk: false };
  }
  const parsed = schema.safeParse(value);
  return parsed.success ? { outputOk: true, parsedOutput: parsed.data as Json } : { outputOk: false };
}

/** A final message often wraps its JSON in a code fence. */
function stripFence(text: string): string {
  const match = /^\s*```[a-zA-Z]*\n([\s\S]*?)\n```\s*$/.exec(text);
  return match === null ? text : match[1];
}
