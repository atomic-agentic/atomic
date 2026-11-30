import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import { createElement } from "react";
import { inputHash } from "../src/canonical.ts";
import type { Json } from "../src/host.ts";
import { encodeKey } from "../src/keys.ts";
import { openReferenceHost, type ReferenceHost } from "../src/refhost/sqlite_host.ts";
import { openFakeSink } from "../src/refhost/testing/fake_sink.ts";
import { Ask, Effect, Prompt } from "../src/renderer/elements.tsx";
import { type AtomalRoot, openRoot } from "../src/renderer/root.ts";
import {
  boundaryFailure,
  BoundedRequest,
  CommitMarker,
  SuspendingRequest,
} from "./agents/commit_effect_lifecycle.tsx";
import { Discarded, Hideable, KeyedCancel } from "./agents/commit_suspense.tsx";
import { spike, startWorker, tempDb, type TestDb } from "./harness.ts";

const journal = "commit-only";
const boundary = new URL("./agents/commit_boundary.tsx", import.meta.url).href + "#CommitBoundary";

function entries(db: TestDb, kinds = ["command", "error", "settle"]) {
  return db.sql.prepare(`
    SELECT kind, key, payload FROM entries
    WHERE journal = ? ORDER BY seq
  `).all(journal).filter(({ kind }) => typeof kind === "string" && kinds.includes(kind)).map(
    ({ kind, key, payload }) => {
      assert(typeof payload === "string");
      return { kind, key, payload: JSON.parse(payload) as Json };
    },
  );
}

function commandKeys(db: TestDb) {
  return db.sql.prepare(
    "SELECT key, command, seq FROM renderer_commands WHERE journal = ? ORDER BY seq",
  ).all(journal);
}

function cancel(target: string, reason?: string) {
  return {
    kind: "command",
    key: `${journal}/${target}`,
    payload: { command: "cancel", from: "renderer", ...(reason === undefined ? {} : { reason }) },
  };
}

async function until(message: string, predicate: () => boolean): Promise<void> {
  const deadline = performance.now() + 5_000;
  while (!predicate()) {
    assert(performance.now() < deadline, message);
    await delay(10);
  }
}

async function withRoot(run: (db: TestDb, root: AtomalRoot) => Promise<void>, strict = false): Promise<void> {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const claim = await db.host.claim({ journal, worker: "in-process", ttlMs: 30_000 });
    assert(claim.status === "held", `expected a held claim, got ${claim.status}`);
    const uncaught: unknown[] = [];
    const root = await openRoot(db.host, journal, claim.epoch, {
      strict,
      onUncaughtError: (error) => uncaught.push(error),
    });
    try {
      await run(db, root);
    } finally {
      root.unmount();
      await root.idle();
    }
    assertEquals(uncaught, []);
    assertEquals(root.issues, []);
  } finally {
    await db.close();
  }
}

function shows(root: AtomalRoot, text: string): boolean {
  return root.container.children.some(
    (child) =>
      child.kind === "prompt" && child.children.some(
        (content) => content.kind === "text" && content.text === text,
      ),
  );
}

// An in-process root exposes render counts and host instance identity between commits.
for (const strict of [false, true]) {
  spike(
    2,
    strict ? "discarded StrictMode double render records nothing" : "discarded render records nothing",
    () =>
      withRoot(async (db, root) => {
        const pending = Promise.withResolvers<void>();
        const renders: string[] = [];
        root.render(createElement(Discarded, {
          pending: pending.promise,
          onRequestsRender: () => renders.push("requests"),
          onWaitRender: () => renders.push("wait"),
        }));
        await until("Suspense committed the fallback", () => shows(root, "waiting"));
        assertEquals(
          renders.slice(0, renders.indexOf("wait") + 1),
          strict ? ["requests", "requests", "wait"] : ["requests", "wait"],
          "the request component renders before its sibling first suspends",
        );
        await root.idle();
        assertEquals(entries(db), []);
        assertEquals(commandKeys(db), []);

        root.render(createElement(Prompt, null, "replacement"));
        await until("the replacement committed", () => shows(root, "replacement"));
        pending.resolve();
        await root.idle();
        assertEquals(entries(db), []);
        assertEquals(commandKeys(db), []);
      }, strict),
  );
}

spike(2, "hiding and revealing a committed Cancel keeps one command", () =>
  withRoot(async (db, root) => {
    const pending = Promise.withResolvers<void>();
    const expected = [cancel("branch/loser")];
    root.render(createElement(Hideable));
    await until("the initial Cancel committed", () => entries(db).length > 0);
    const [instance] = root.container.children;
    assert(instance?.kind === "request");
    assertEquals(instance.hidden, false);
    assertEquals(entries(db), expected);
    const recorded = commandKeys(db);
    assertEquals(recorded.map(({ key, command }) => ({ key, command })), [
      { key: `${journal}/branch/loser`, command: "cancel" },
    ]);

    root.render(createElement(Hideable, { pending: pending.promise }));
    await until("the scope hid its Cancel", () => instance.hidden);
    await root.idle();
    assert(root.container.children.includes(instance), "hiding keeps the committed Cancel attached");
    assertEquals(entries(db), expected);
    assertEquals(commandKeys(db), recorded);

    pending.resolve();
    await until("the scope revealed its Cancel", () => !instance.hidden);
    await root.idle();
    assert(root.container.children.includes(instance), "revealing keeps the same Cancel attached");
    assertEquals(entries(db), expected);
    assertEquals(commandKeys(db), recorded);
  }));

spike(2, "an error boundary removes a committed Cancel and keeps the command", async () => {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const worker = startWorker({ db: db.path, journal, worker: "boundary", agent: boundary, ttlMs: 750 });
    try {
      await worker.next((event) => event.event === "rendered");
      await until("the worker committed Cancel before the boundary failed", () => entries(db).length > 0);
      assertEquals(entries(db), [cancel("loser")]);
      const recorded = commandKeys(db);
      assertEquals(recorded.map(({ key, command }) => ({ key, command })), [
        { key: `${journal}/loser`, command: "cancel" },
      ]);

      const operator = openReferenceHost({ path: db.path, channels: { trigger: { from: ["operator"] } } });
      try {
        await operator.post({ channel: "trigger", from: "operator", message: "throw" });
      } finally {
        operator.closeDatabase();
      }
      await worker.next((event) => event.event === "closed");
      assertEquals((await worker.exit).code, 0, await worker.stderr());
      assertEquals(worker.events.filter((event) => event.event === "issue"), []);
      assertEquals(entries(db), [
        cancel("loser"),
        {
          kind: "error",
          key: `${journal}/$error`,
          payload: { name: "Error", message: "commit spike boundary failure" },
        },
        {
          kind: "settle",
          key: `${journal}/$settle`,
          payload: { status: "done", output: "caught" },
        },
      ]);
      assertEquals(commandKeys(db), recorded);
    } finally {
      await worker.kill();
    }
  } finally {
    await db.close();
  }
});

spike(
  2,
  "remounting Cancel records another command only for a new target",
  () =>
    withRoot(async (db, root) => {
      async function mount(reactKey: string, scope: string) {
        const previous = root.container.children[0];
        root.render(createElement(KeyedCancel, { reactKey, scope }));
        await until(`Cancel at React key ${reactKey} mounted`, () => {
          const [instance] = root.container.children;
          return instance?.kind === "request" && instance.mounted && instance !== previous;
        });
        await root.idle();
      }

      await mount("first", "loser");
      assertEquals(entries(db), [cancel("loser", "first")]);
      const recorded = commandKeys(db);
      await mount("same-target", "loser");
      assertEquals(entries(db), [cancel("loser", "first")]);
      assertEquals(commandKeys(db), recorded);
      await mount("new-target", "other");
      assertEquals(entries(db), [cancel("loser", "first"), cancel("other", "new-target")]);
      assertEquals(commandKeys(db).map(({ key, command }) => ({ key, command })), [
        { key: `${journal}/loser`, command: "cancel" },
        { key: `${journal}/other`, command: "cancel" },
      ]);
    }),
);

const tool = { name: "commit-sink", binding: { destination: "spike" } };
const effectInput = { message: "deliver once" };
const question = "Approve the delivery?";
const requestKey = `${journal}/request`;
const dispatchedKey = `${journal}/dispatched`;
const proposalHash = await inputHash(effectInput);
type Element = "Effect" | "Ask";

function request(element: Element, name = "request") {
  return element === "Effect"
    ? createElement(Effect, { name, tool, input: effectInput })
    : createElement(Ask, { name, question, about: { tool, input: effectInput } });
}

type RequestCall = { method: "propose" | "ask"; key: string } | {
  method: "hold";
  key: string;
  held: boolean;
  isHeld?: boolean;
};

interface RequestFixture {
  db: TestDb;
  root: AtomalRoot;
  host: ReferenceHost;
  sink: ReturnType<typeof openFakeSink>;
  calls: RequestCall[];
  releaseDelivery(): void;
}

// Run React locally to drive renders and observe the host calls that journal deduplication
// would otherwise hide. The calls go through to the reference host and its file-backed sink.
async function withRequestRoot(
  run: (fixture: RequestFixture) => Promise<void>,
  { strict = false, pauseDelivery = false } = {},
): Promise<void> {
  const db = await tempDb();
  const cleanup = new DisposableStack();
  const delivery = Promise.withResolvers<void>();
  if (!pauseDelivery) delivery.resolve();
  const calls: RequestCall[] = [];
  const uncaught: unknown[] = [];
  try {
    const sink = openFakeSink(`${db.dir}/sink.sqlite`, { name: tool.name, dedupesById: false });
    cleanup.defer(() => sink.close());
    const host = openReferenceHost({
      path: db.path,
      policy: ({ key }) => encodeKey(key) === dispatchedKey ? "allow" : undefined,
      tools: [{
        ...sink,
        async send(operationId, binding, input) {
          await delivery.promise;
          return await sink.send(operationId, binding, input);
        },
      }],
    });
    cleanup.defer(() => host.closeDatabase());
    try {
      await host.createBead({ journal, effects: { [tool.name]: {} } });
      const claim = await host.claim({ journal, worker: "in-process", ttlMs: 30_000 });
      assert(claim.status === "held", `expected a held claim, got ${claim.status}`);
      const root = await openRoot(
        {
          ...host,
          propose(req) {
            calls.push({ method: "propose", key: encodeKey(req.key) });
            return host.propose(req);
          },
          ask(req) {
            calls.push({ method: "ask", key: encodeKey(req.key) });
            return host.ask(req);
          },
          async hold(req) {
            const call: RequestCall = { method: "hold", key: encodeKey(req.key), held: req.held };
            calls.push(call);
            const result = await host.hold(req);
            call.isHeld = result.stage === "held";
            return result;
          },
        },
        journal,
        claim.epoch,
        {
          strict,
          onUncaughtError: (error) => uncaught.push(error),
        },
      );
      try {
        await run({ db, root, host, sink, calls, releaseDelivery: () => delivery.resolve() });
        assertEquals(uncaught, []);
        assertEquals(root.issues, []);
      } finally {
        // Cleanup itself removes any remaining requests, after the tested lifecycle has ended.
        root.unmount();
        await root.idle();
      }
    } finally {
      delivery.resolve();
      await host.drain();
    }
  } finally {
    try {
      cleanup.dispose();
    } finally {
      await db.close();
    }
  }
}

function requestState(db: TestDb) {
  return {
    effects: db.sql.prepare(`
      SELECT key, stage, held_from, gate_id, operation_id, intent_at, outcome_id
      FROM effect_requests WHERE journal = ? ORDER BY key
    `).all(journal),
    gates: db.sql.prepare(`
      SELECT key, kind, gate_id, status, outcome_id,
        EXISTS (SELECT 1 FROM ask_holds WHERE gate_id = request_gates.gate_id) AS held
      FROM request_gates WHERE journal = ? ORDER BY key
    `).all(journal),
    journal: entries(db, ["proposal", "ask", "outcome"]),
  };
}

function pendingRequest({ db, sink }: RequestFixture, element: Element) {
  const state = requestState(db);
  const gateId = state.gates[0]?.gate_id;
  assert(typeof gateId === "string" && gateId.length > 0, "the request opened a gate");
  assertEquals(state.gates, [{
    key: requestKey,
    kind: element === "Effect" ? "effect" : "ask",
    gate_id: gateId,
    status: null,
    outcome_id: null,
    held: 0,
  }]);
  const operationId = state.effects[0]?.operation_id;
  if (element === "Effect") {
    assert(typeof operationId === "string" && operationId.length > 0, "the effect has an operation id");
    assertEquals(state.effects, [{
      key: requestKey,
      stage: "gated",
      held_from: null,
      gate_id: gateId,
      operation_id: operationId,
      intent_at: null,
      outcome_id: null,
    }]);
    assertEquals(state.journal, [{
      kind: "proposal",
      key: requestKey,
      payload: { tool, inputHash: proposalHash, operationId },
    }]);
  } else {
    assertEquals(state.effects, []);
    assertEquals(state.journal, [{ kind: "ask", key: requestKey, payload: { gateId, question } }]);
  }
  assertEquals(sink.total(), 0);
  return { state, gateId };
}

async function answerRequest(
  fixture: RequestFixture,
  element: Element,
  { state: before, gateId } = pendingRequest(fixture, element),
) {
  const { host, db, sink } = fixture;
  await host.answer({ gateId, status: "done", by: "operator" });
  await host.drain();
  const after = requestState(db);
  const [gate] = after.gates;
  const [effect] = after.effects;
  const outcomeId = element === "Effect" ? effect?.outcome_id : gate?.outcome_id;
  assert(typeof outcomeId === "string" && outcomeId.length > 0, "the answer produced an outcome");
  assertEquals(after.gates, [{
    ...before.gates[0],
    status: "done",
    outcome_id: element === "Ask" ? outcomeId : null,
    held: 0,
  }]);
  if (element === "Effect") {
    assert(typeof effect.intent_at === "number", "the approved effect reached intent");
    assertEquals(after.effects, [{
      ...before.effects[0],
      stage: "done",
      intent_at: effect.intent_at,
      outcome_id: outcomeId,
    }]);
    assert(typeof effect.operation_id === "string");
    assertEquals(sink.count(effect.operation_id), 1);
    assertEquals(sink.total(), 1);
  } else {
    assertEquals(after.effects, []);
    assertEquals(sink.total(), 0);
  }
  assertEquals(after.journal, [...before.journal, {
    key: requestKey,
    kind: "outcome",
    payload: {
      status: "done",
      outcomeId,
      ...(element === "Effect" ? { value: effectInput } : { by: "operator" }),
    },
  }]);
}

function initialCall(element: Element): RequestCall {
  return { method: element === "Effect" ? "propose" : "ask", key: requestKey };
}

for (const element of ["Effect", "Ask"] as const) {
  spike(2, `${element} discarded before commit issues nothing`, async () => {
    for (const strict of [false, true]) {
      await withRequestRoot(async ({ db, root, sink, calls }) => {
        const pending = Promise.withResolvers<void>();
        const renders: string[] = [];
        const commits: string[] = [];
        root.render(createElement(SuspendingRequest, {
          renderRequest: () => {
            renders.push("request");
            return request(element);
          },
          pending: pending.promise,
          onWaitRender: () => renders.push("wait"),
          onVisible: () => commits.push("request"),
          onFallback: () => commits.push("fallback"),
        }));
        await until("Suspense committed the fallback", () => commits.includes("fallback"));
        assertEquals(
          renders.slice(0, renders.indexOf("wait") + 1),
          strict ? ["request", "request", "wait"] : ["request", "wait"],
        );
        await root.idle();
        assertEquals(requestState(db), { effects: [], gates: [], journal: [] });
        assertEquals(sink.total(), 0);
        assertEquals(calls, []);

        root.render(createElement(CommitMarker, { onCommit: () => commits.push("replacement") }));
        await until("the replacement committed", () => commits.includes("replacement"));
        pending.resolve();
        await delay(0);
        await root.idle();
        assert(!commits.includes("request"), "the request subtree never committed");
        assertEquals(requestState(db), { effects: [], gates: [], journal: [] });
        assertEquals(sink.total(), 0);
        assertEquals(calls, []);
      }, { strict });
    }
  });

  spike(
    2,
    `${element} stays in force while hidden and is not reissued on reveal`,
    () =>
      withRequestRoot(async (fixture) => {
        const { db, root, sink, calls } = fixture;
        const pending = Promise.withResolvers<void>();
        const commits: string[] = [];
        const render = (wait?: Promise<void>) =>
          root.render(createElement(SuspendingRequest, {
            renderRequest: () => request(element),
            pending: wait,
            onVisible: visible,
            onFallback: hidden,
          }));
        const visible = () => commits.push("visible");
        const hidden = () => commits.push("hidden");
        render();
        await until("the request first committed", () => commits.length === 1);
        await root.idle();
        const { state: before } = pendingRequest(fixture, element);

        render(pending.promise);
        await until("the subtree suspended and its fallback committed", () => commits.length === 2);
        await root.idle();
        assertEquals(commits, ["visible", "hidden"]);
        assertEquals(requestState(db), before);
        assertEquals(calls, [initialCall(element)]);
        await answerRequest(fixture, element);
        const answered = requestState(db);

        pending.resolve();
        await until("the subtree committed again on reveal", () => commits.length === 3);
        await root.idle();
        assertEquals(commits, ["visible", "hidden", "visible"]);
        assertEquals(requestState(db), answered);
        assertEquals(calls, [initialCall(element)]);
        assertEquals(sink.total(), element === "Effect" ? 1 : 0);
      }),
  );
}

spike(
  2,
  "Effect is held when an error boundary removes it",
  () =>
    withRequestRoot(async ({ db, root, host, sink, calls, releaseDelivery }) => {
      const render = (failed: boolean) =>
        root.render(createElement(
          BoundedRequest,
          { failed },
          request("Effect"),
          request("Effect", "dispatched"),
        ));
      render(false);
      await until("a gated effect and a dispatched effect committed", () => {
        const { effects } = requestState(db);
        return effects.length === 2 && effects[0].stage === "dispatched" && effects[1].stage === "gated";
      });
      await root.idle();
      const before = requestState(db);
      const [dispatched, pending] = before.effects;
      const [gate] = before.gates;
      assertEquals([dispatched.key, pending.key], [dispatchedKey, requestKey]);
      assertEquals([before.gates.length, gate.key, gate.kind, gate.status], [1, requestKey, "effect", null]);
      assert(typeof pending.gate_id === "string");
      assertEquals(pending.gate_id, gate.gate_id);
      assert(typeof dispatched.operation_id === "string" && typeof pending.operation_id === "string");
      assertEquals(
        before.journal.toSorted((a, b) => String(a.key).localeCompare(String(b.key))),
        [
          [dispatchedKey, dispatched.operation_id],
          [requestKey, pending.operation_id],
        ].map(([key, operationId]) => ({
          kind: "proposal",
          key,
          payload: { tool, inputHash: proposalHash, operationId },
        })),
      );
      assertEquals(sink.total(), 0);

      render(true);
      await checkBoundary(db, root);
      assertEquals(calls.filter(({ method }) => method === "hold"), [
        { method: "hold", key: requestKey, held: true, isHeld: true },
        { method: "hold", key: dispatchedKey, held: true, isHeld: false },
      ]);
      const held = { ...pending, stage: "held", held_from: "gated", intent_at: null };
      assertEquals(requestState(db), { ...before, effects: [dispatched, held] });
      await host.answer({ gateId: pending.gate_id, status: "done", by: "operator" });
      assertEquals(requestState(db), {
        ...before,
        effects: [dispatched, held],
        gates: [{ ...gate, status: "done" }],
      });
      assertEquals(sink.total(), 0);

      releaseDelivery();
      await host.drain();
      const after = requestState(db);
      const outcomeId = after.effects[0]?.outcome_id;
      assert(typeof outcomeId === "string" && outcomeId.length > 0, "the in-flight delivery finished");
      assertEquals(after.effects, [{ ...dispatched, stage: "done", outcome_id: outcomeId }, held]);
      assertEquals(after.journal, [...before.journal, {
        kind: "outcome",
        key: dispatchedKey,
        payload: { status: "done", value: effectInput, outcomeId },
      }]);
      assertEquals(sink.count(dispatched.operation_id), 1);
      assertEquals(sink.count(pending.operation_id), 0);
      assertEquals(sink.total(), 1);
    }, { pauseDelivery: true }),
);

async function checkBoundary(db: TestDb, root: AtomalRoot) {
  await until("the error boundary recorded the thrown error", () => entries(db).length > 0);
  await root.idle();
  assertEquals(entries(db), [{
    kind: "error",
    key: `${journal}/$error`,
    payload: { name: "Error", message: boundaryFailure },
  }]);
  assertEquals(root.issues, [], "the host accepted the hold when the boundary removed the request");
}

spike(2, "Ask is held when an error boundary removes it", () =>
  withRequestRoot(async (fixture) => {
    const { root, db, sink, calls } = fixture;
    const render = (failed: boolean) =>
      root.render(createElement(BoundedRequest, { failed }, request("Ask")));
    render(false);
    await until("the Ask committed before the boundary failed", () => requestState(db).gates.length > 0);
    await root.idle();
    const { state: before, gateId } = pendingRequest(fixture, "Ask");

    render(true);
    await checkBoundary(db, root);
    assertEquals(calls, [initialCall("Ask"), { method: "hold", key: requestKey, held: true, isHeld: true }]);
    const held = { ...before, gates: [{ ...before.gates[0], held: 1 }] };
    assertEquals(requestState(db), held);
    assertEquals(sink.total(), 0);
    await answerRequest(fixture, "Ask", { state: held, gateId });
  }));

for (const element of ["Effect", "Ask"] as const) {
  spike(
    2,
    `${element} is held and resumed across a React remount under the same request key`,
    () =>
      withRequestRoot(async (fixture) => {
        const { root, db, calls } = fixture;
        const commits: string[] = [];
        async function mount(reactKey: string) {
          root.render(createElement(CommitMarker, {
            key: reactKey,
            onCommit: () => commits.push(reactKey),
          }, request(element)));
          await until(`the subtree at React key ${reactKey} committed`, () => commits.includes(reactKey));
          await root.idle();
        }

        await mount("first");
        const { state: before } = pendingRequest(fixture, element);
        await mount("second");
        assertEquals(root.issues, [], "the host accepted hold and resume during the remount");
        assertEquals(calls, [
          initialCall(element),
          { method: "hold", key: requestKey, held: true, isHeld: true },
          initialCall(element),
          { method: "hold", key: requestKey, held: false, isHeld: false },
        ]);
        assertEquals(requestState(db), before);
        await answerRequest(fixture, element);
      }),
  );
}
