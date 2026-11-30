import { assert, assertEquals, assertFalse, assertNotEquals } from "@std/assert";
import type { CodexAgentSpec, JournalEntry, Json, TurnPayload } from "../host.ts";
import { type AgentPlanState, type Plan, planNext, rendererContextHash, specHash } from "./codex_turns.ts";
import { JournalStore } from "./journal_store.ts";
import { settleKey, turnKey } from "./runtime.ts";
import { ScriptedTurns } from "./testing/scripted_turns.ts";

const agent = [{ name: "j" }, { name: "coder" }];
const spec: CodexAgentSpec = {
  model: "coder",
  instructions: "Fix the test.",
  worktree: "fix",
  sandbox: "workspace-write",
};
const initial: AgentPlanState = {
  agent,
  spec,
  maxTurns: 5,
  inputs: { session: "test details", turn: "current state" },
  turns: [],
  baseCommit: "base",
};

function turnEntry(id: number, payload: Partial<TurnPayload> = {}): JournalEntry {
  return {
    journal: "j",
    epoch: 1,
    seq: id,
    key: turnKey(agent, id),
    kind: "turn",
    payload: {
      status: "completed",
      threadId: `thread-${id}`,
      turnId: `turn-${id}`,
      baseCommit: "base",
      commit: `commit-${id}`,
      output: `output ${id}`,
      usage: { inputTokens: 2, outputTokens: 3 },
      ...payload,
    },
  };
}

const afterFirst: AgentPlanState = {
  ...initial,
  turns: [turnEntry(1)],
  lastInputs: initial.inputs,
  until: true,
};

function plannedTurn(state: AgentPlanState): Extract<Plan, { kind: "turn" }> {
  const plan = planNext(state);
  assert(plan.kind === "turn", `Expected a turn, got ${plan.kind}`);
  return plan;
}

Deno.test("renderer message fingerprint is stable across UTF-8 and escaped JSON", () => {
  assertEquals(
    rendererContextHash("Use café.\n", '工具\t"quoted"'),
    "sha256:8513f62280c81fca53f8303b7e142a5fd1284993e96e99ed97825a55fa26ae7c",
  );
});

Deno.test("the first turn has both input sections and no checkpoint", () => {
  const plan = plannedTurn(initial);
  assertEquals(plan, {
    kind: "turn",
    reason: "first-turn",
    codexConfigId: specHash(spec),
    request: { key: turnKey(agent, 1), agent: spec, input: "Session\ntest details\n\nTurn\ncurrent state" },
  });
  assertEquals(planNext({ ...initial, inFlight: plan.request.key }), { kind: "wait" });
  assertEquals(planNext({ ...afterFirst, inFlight: plan.request.key }), {
    kind: "settle",
    payload: { status: "done", commit: "commit-1", output: "output 1" },
  });
});

Deno.test("a passed check settles with the last completed output despite a change to Session", () => {
  const inputs = { ...initial.inputs, session: "changed session" };
  assertEquals(planNext({ ...afterFirst, inputs, outputOk: true, parsedOutput: null }), {
    kind: "settle",
    payload: { status: "done", commit: "commit-1", output: null },
  });
});

Deno.test("a change to Turn alone starts another turn and carries even a cleared value", () => {
  const plan = plannedTurn({ ...afterFirst, inputs: { session: "ignored", turn: "" } });
  assertEquals(plan.reason, "turn-changed");
  assertEquals(plan.request.key, turnKey(agent, 2));
  assertEquals(plan.request.input, "Turn\n");
  assertEquals(plan.request.after, { threadId: "thread-1", turnId: "turn-1", commit: "commit-1" });
});

Deno.test("an output parse failure takes precedence over check feedback and retains changed Turn input", () => {
  const invalid = { ...afterFirst, outputOk: false };
  assertEquals(plannedTurn(invalid).reason, "invalid-output");
  assertEquals(
    plannedTurn(invalid).request.input,
    "Output\nThe last turn's output did not match the schema.",
  );
  const plan = plannedTurn({
    ...invalid,
    until: "old feedback",
    inputs: { session: "ignored", turn: "new" },
  });
  assertEquals(plan.request.input, "Turn\nnew\n\nOutput\nThe last turn's output did not match the schema.");
});

Deno.test("only true passes until, and a reported JSON value is included as feedback", () => {
  const cases: [Json | undefined, string][] = [
    [undefined, ""],
    [null, "Until\nnull"],
    [false, "Until\nfalse"],
    [0, "Until\n0"],
    ["", "Until\n"],
    [{ failures: ["test"] }, 'Until\n{"failures":["test"]}'],
  ];
  for (const [until, feedback] of cases) {
    const plan = plannedTurn({ ...afterFirst, until });
    assertEquals(plan.reason, "until-unmet");
    assertEquals(plan.request.input, feedback);
  }
  const changed = plannedTurn({
    ...afterFirst,
    until: "test failed",
    inputs: { session: "ignored", turn: "new" },
  });
  assertEquals(changed.request.input, "Turn\nnew\n\nUntil\ntest failed");
});

Deno.test("the config ID follows the frozen spec across turns and includes all of its settings", () => {
  const first = plannedTurn(initial);
  const second = plannedTurn({ ...afterFirst, until: false });
  assertEquals(first.codexConfigId, second.codexConfigId);
  assertEquals(specHash({ ...spec, allowHosts: [] }), first.codexConfigId);
  assertEquals(
    specHash({
      instructions: spec.instructions,
      sandbox: spec.sandbox,
      worktree: spec.worktree,
      model: spec.model,
    }),
    first.codexConfigId,
  );
  for (
    const change of [
      { model: "other" },
      { worktree: "other" },
      { sandbox: "read-only" },
      { instructions: "Make a change." },
      { allowHosts: ["localhost"] },
    ] satisfies Partial<CodexAgentSpec>[]
  ) {
    assertNotEquals(specHash({ ...spec, ...change }), first.codexConfigId);
  }
});

Deno.test("token budget sums both token counts across completed and interrupted attempts", () => {
  const turns = [turnEntry(1), turnEntry(2, { status: "interrupted" })];
  const state = { ...afterFirst, turns, maxTokens: 10 };
  assertEquals(planNext(state), {
    kind: "settle",
    payload: { status: "out-of-budget", commit: "commit-1", output: "output 1" },
  });
  assertEquals(plannedTurn({ ...state, maxTokens: 11 }).reason, "retry");
  assertEquals(planNext({ ...initial, maxTokens: 0 }), {
    kind: "settle",
    payload: { status: "out-of-budget", commit: "base", output: null },
  });
  assertEquals(planNext({ ...afterFirst, maxTokens: 4 }), {
    kind: "settle",
    payload: { status: "done", commit: "commit-1", output: "output 1" },
  });
});

Deno.test("a failed attempt uses a turn slot and contributes no settled output or checkpoint", () => {
  const turns = [turnEntry(1, { status: "failed", commit: "failed-edit", output: "failed output" })];
  assertEquals(planNext({ ...initial, turns, maxTurns: 1 }), {
    kind: "settle",
    payload: { status: "out-of-budget", commit: "base", output: null },
  });
  const retry = plannedTurn({ ...initial, turns });
  assertEquals(retry.reason, "retry");
  assertEquals(retry.request.key, [...agent, { name: "$turn", id: "1", attempt: 1 }]);
  assertFalse(Object.hasOwn(retry.request, "after"));
});

async function runAttempt(
  host: ScriptedTurns,
  store: JournalStore,
  state: AgentPlanState,
): Promise<JournalEntry> {
  const { request } = plannedTurn(state);
  assertEquals(await host.turn({ ...request, journal: store.journal, epoch: store.epoch }), {
    status: "started",
  });
  assertEquals(planNext({ ...state, inFlight: request.key }), { kind: "wait" });
  const folded = await host.fold({ journal: store.journal, after: store.head, waitMs: 1_000 });
  store.apply(folded.entries);
  const entry = store.first(request.key, "turn");
  assert(entry, `Expected a terminal entry for ${JSON.stringify(request.key)}`);
  return entry;
}

Deno.test("the scripted coder receives the failing test output and settles at the passing commit", async () => {
  const host = new ScriptedTurns([
    { status: "completed", output: "first edit", commit: "first" },
    { status: "completed", output: "test fixed", commit: "passing" },
  ], initial.baseCommit);
  const store = new JournalStore(host, "j", 1);
  try {
    let state: AgentPlanState = { ...initial, maxTurns: 2 };
    const first = await runAttempt(host, store, state);
    state = {
      ...state,
      lastInputs: state.inputs,
      turns: store.within(agent, "turn"),
      until: "FAIL test_parse\nexpected 42, got 0",
    };
    const second = await runAttempt(host, store, state);
    assertEquals(host.requests("turn").map(({ input, after }) => ({ input, after })), [
      { input: "Session\ntest details\n\nTurn\ncurrent state", after: undefined },
      {
        input: "Until\nFAIL test_parse\nexpected 42, got 0",
        after: { threadId: "thread-1", turnId: "turn-1", commit: "first" },
      },
    ]);
    assertEquals(first.key, turnKey(agent, 1));
    assertEquals(second.key, turnKey(agent, 2));
    state = { ...state, turns: store.within(agent, "turn") };
    assertEquals(planNext(state), {
      kind: "settle",
      payload: { status: "out-of-budget", commit: "passing", output: "test fixed" },
    });
    const settlement = planNext({ ...state, until: true });
    assert(settlement.kind === "settle");
    const [entry] = await store.append([{
      key: settleKey(agent),
      kind: "settle",
      payload: { ...settlement.payload },
    }]);
    assertEquals(entry.payload, { status: "done", commit: "passing", output: "test fixed" });
  } finally {
    host.shutdown();
  }
});

Deno.test("a killed first turn discards partial work and retries in a fresh thread at the base commit", async () => {
  const host = new ScriptedTurns([
    { status: "interrupted", killedMidway: true, output: "partial transcript", commit: "partial edit" },
    { status: "completed", output: "fixed", commit: "fixed" },
  ], initial.baseCommit);
  const store = new JournalStore(host, "j", 1);
  try {
    const killed = await runAttempt(host, store, initial);
    assertEquals(killed.payload, {
      status: "interrupted",
      threadId: "thread-1",
      turnId: "turn-1",
      baseCommit: "base",
      commit: "base",
      output: "",
      usage: { inputTokens: 0, outputTokens: 0 },
    });
    const [firstRequest] = host.requests("turn");
    const retried = await runAttempt(host, store, {
      ...initial,
      turns: store.within(agent, "turn"),
      inputs: { session: "changed session", turn: "changed turn" },
      lastAttemptInput: firstRequest.input,
    });
    const [, retryRequest] = host.requests("turn");
    assertEquals(retried.key, [...agent, { name: "$turn", id: "1", attempt: 1 }]);
    assertFalse(Object.hasOwn(retryRequest, "after"));
    assertEquals(retryRequest.input, firstRequest.input);
    assertEquals(retried.payload, {
      status: "completed",
      threadId: "thread-2",
      turnId: "turn-2",
      baseCommit: "base",
      commit: "fixed",
      output: "fixed",
      usage: { inputTokens: 0, outputTokens: 0 },
    });
    assertEquals(host.discardedPartialWork, [killed.key]);
  } finally {
    host.shutdown();
  }
});

Deno.test("retries after a completed turn fork at its checkpoint through interruption and failure", async () => {
  const host = new ScriptedTurns([
    { status: "completed", output: "first edit", commit: "first" },
    { status: "interrupted", killedMidway: true, output: "partial transcript", commit: "partial edit" },
    { status: "failed", output: "failed output", commit: "failed edit" },
    { status: "completed", output: "fixed", commit: "passing" },
  ], initial.baseCommit);
  const store = new JournalStore(host, "j", 1);
  try {
    await runAttempt(host, store, initial);
    const state = () => ({
      ...initial,
      lastInputs: initial.inputs,
      until: "test still fails",
      turns: store.within(agent, "turn"),
    });
    const killed = await runAttempt(host, store, state());
    const failed = await runAttempt(host, store, state());
    const retried = await runAttempt(host, store, state());
    const requests = host.requests("turn").slice(1);
    assertEquals(requests.map(({ key }) => key), [
      turnKey(agent, 2),
      [...agent, { name: "$turn", id: "2", attempt: 1 }],
      [...agent, { name: "$turn", id: "2", attempt: 2 }],
    ]);
    for (const { after, input } of requests) {
      assertEquals(after, { threadId: "thread-1", turnId: "turn-1", commit: "first" });
      assertEquals(input, "Until\ntest still fails");
    }
    assertEquals(host.discardedPartialWork, [killed.key]);
    assertEquals(failed.payload, {
      status: "failed",
      threadId: "thread-3",
      turnId: "turn-3",
      baseCommit: "first",
      commit: "failed edit",
      output: "failed output",
      usage: { inputTokens: 0, outputTokens: 0 },
    });
    assertEquals(retried.payload, {
      status: "completed",
      threadId: "thread-4",
      turnId: "turn-4",
      baseCommit: "first",
      commit: "passing",
      output: "fixed",
      usage: { inputTokens: 0, outputTokens: 0 },
    });
    assertEquals(plannedTurn(state()).request.key, turnKey(agent, 3));
  } finally {
    host.shutdown();
  }
});

Deno.test("the scripted host deduplicates a turn before and after its delayed fold entry", async () => {
  const host = new ScriptedTurns(
    [{ status: "completed", output: "once", commit: "once" }],
    initial.baseCommit,
  );
  const request = { ...plannedTurn(initial).request, journal: "j", epoch: 1 };
  try {
    assertEquals(await host.turn(request), { status: "started" });
    assertEquals(await host.turn(request), { status: "existing" });
    assertEquals(host.journalEntries("j"), []);
    const folded = await host.fold({ journal: "j", after: 0, waitMs: 1_000 });
    assertEquals(folded.entries.map(({ key, kind }) => ({ key, kind })), [{
      key: request.key,
      kind: "turn",
    }]);
    assertEquals(await host.turn(request), { status: "existing" });
    assertEquals(host.journalEntries("j").length, 1);
    assertEquals(host.requests("turn"), [request, request, request]);
  } finally {
    host.shutdown();
  }
});
