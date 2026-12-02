import { assert, assertEquals, assertNotEquals } from "@std/assert";
import { fileURLToPath } from "node:url";
import { inputHash } from "../canonical.ts";
import type {
  AskRequest,
  CreateBeadRequest,
  Json,
  Key,
  OutcomePayload,
  ProposeRequest,
  ProposeResult,
} from "../host.ts";
import { openReferenceHost, type ReferenceHost, type ReferenceHostOptions } from "./sqlite_host.ts";
import { openFakeSink } from "./testing/fake_sink.ts";
import { rejects } from "./testing/fixture.ts";

const tmp = fileURLToPath(new URL("../../.tmp/", import.meta.url));
const worker = fileURLToPath(new URL("./testing/effect_worker.ts", import.meta.url));
const journal = "bead";
const tool = { name: "sink", binding: { b: 2, a: 1 } };
const input = { b: [1, 2], a: null };
const key = (name: string, bead = journal, scope?: Key[number]): Key => [
  { name: bead },
  ...(scope ? [scope] : []),
  { name },
];
const request = (epoch: number, name = "send", bead = journal): ProposeRequest => ({
  journal: bead,
  epoch,
  key: key(name, bead),
  tool,
  input,
});

type Sink = ReturnType<typeof openFakeSink>;

interface Fixture {
  host: ReferenceHost;
  sink: Sink;
  path: string;
  sinkPath: string;
  setTime(now: number): void;
  reopen(options?: Partial<ReferenceHostOptions>): ReferenceHost;
}

async function withEffects(
  run: (fixture: Fixture) => Promise<void>,
  options: Omit<ReferenceHostOptions, "path" | "now" | "tools"> = {},
  sinkOptions: Partial<Parameters<typeof openFakeSink>[1]> = {},
  configureTools: (sink: Sink) => ReferenceHostOptions["tools"] = (sink) => [sink],
) {
  await Deno.mkdir(tmp, { recursive: true });
  const dir = await Deno.makeTempDir({ dir: tmp, prefix: "effects-" });
  const path = `${dir}/journal.db`;
  const sinkPath = `${dir}/sink.db`;
  try {
    const sink = openFakeSink(sinkPath, { name: "sink", dedupesById: true, ...sinkOptions });
    try {
      let now = 100;
      const tools = configureTools(sink);
      const reopen = (overrides: Partial<ReferenceHostOptions> = {}) =>
        openReferenceHost({ path, now: () => now, tools, ...options, ...overrides });
      const host = reopen();
      try {
        await run({ host, sink, path, sinkPath, setTime: (at) => now = at, reopen });
      } finally {
        try {
          await host.drain();
        } finally {
          host.closeDatabase();
        }
      }
    } finally {
      sink.close();
    }
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

async function claim(host: ReferenceHost, bead = journal) {
  const result = await host.claim({ journal: bead, worker: "test", ttlMs: 10 });
  assert(result.status === "held");
  return result.epoch;
}

async function create(host: ReferenceHost, bead = journal, effects: CreateBeadRequest["effects"] = {
  sink: {},
}, subject?: string) {
  await host.createBead({ journal: bead, effects, ...(subject === undefined ? {} : { subject }) });
  return claim(host, bead);
}

function accept(result: ProposeResult) {
  assert(result.status === "new");
  return result;
}

function gate(result: ProposeResult): string {
  const accepted = accept(result);
  assertEquals(accepted.stage, "gated");
  assert(accepted.gateId);
  return accepted.gateId;
}

async function outcomes(host: ReferenceHost, bead = journal) {
  return (await host.fold({ journal: bead })).entries.filter((entry) => entry.kind === "outcome").map(
    (entry) => ({ key: entry.key, ...entry.payload as unknown as OutcomePayload }),
  );
}

async function refused(host: ReferenceHost, proposal: ProposeRequest, reason: string) {
  const result = accept(await host.propose({ ...proposal, approval: "always" }));
  assertEquals([result.stage, result.gateId], ["refused", undefined]);
  const outcome = (await outcomes(host, proposal.journal)).at(-1);
  assert(outcome);
  assertEquals([outcome.key, outcome.status, outcome.reason], [proposal.key, "refused", reason]);
}

Deno.test("effect intent commits before dispatch and a replay keeps the operation identity", async () => {
  let start!: () => void;
  const started = new Promise<void>((resolve) => start = resolve);
  let release!: () => void;
  const released = new Promise<void>((resolve) => release = resolve);
  let stageAtIntent: Promise<unknown> | undefined;
  let observeIntent: (() => Promise<unknown>) | undefined;
  await withEffects(
    async ({ host, sink }) => {
      try {
        const epoch = await create(host);
        observeIntent = () => host.ledger(journal);
        const proposal = request(epoch);
        const result = accept(await host.propose(proposal));
        assertEquals(result.stage, "intent");
        assert(stageAtIntent);
        const row = {
          journal,
          key: proposal.key,
          tool,
          inputHash: await inputHash(input),
          operationId: result.operationId,
        };
        assertEquals(await stageAtIntent, [{ ...row, stage: "intent" }]);
        await started;
        assertEquals(await host.ledger(journal), [{ ...row, stage: "dispatched" }]);
        assertEquals(await host.hold({ journal, epoch, key: proposal.key, held: true }), {
          stage: "dispatched",
        });
        assertEquals(sink.count(result.operationId), 0);
        const { entries: [entry, ...rest] } = await host.fold({ journal });
        assertEquals(rest, []);
        assertEquals([entry.key, entry.kind, entry.payload], [
          proposal.key,
          "proposal",
          { tool, inputHash: row.inputHash, operationId: result.operationId },
        ]);
        release();
        await host.drain();
        assertEquals(await host.ledger(journal), [{ ...row, stage: "done" }]);

        const replay = await host.propose({
          ...proposal,
          tool: { ...tool, binding: { a: 1, b: 2 } },
          input: { a: null, b: [1, 2] },
        });
        assertEquals(replay, { ...result, status: "existing", stage: "done" });
        await host.drain();
        const entries = (await host.fold({ journal })).entries;
        const [outcome] = await outcomes(host);
        assertEquals(entries.map(({ kind }) => kind), ["proposal", "outcome"]);
        assertEquals([outcome.status, outcome.value], ["done", input]);
        assertNotEquals(outcome.outcomeId, result.operationId);
        assertEquals(sink.count(result.operationId), 1);
        assertEquals(sink.total(), 1);
      } finally {
        release();
      }
    },
    {
      failpoint(name) {
        if (name === "effect:after-intent") stageAtIntent = observeIntent?.();
      },
    },
    {},
    (sink) => [{
      ...sink,
      async send(operationId, binding, input) {
        start();
        await released;
        return sink.send(operationId, binding, input);
      },
    }],
  );
});

Deno.test("each changed effect fingerprint field conflicts without recording anything", () =>
  withEffects(async ({ host, sink }) => {
    const epoch = await create(host);
    const proposal = request(epoch);
    const original = accept(await host.propose(proposal));
    await host.drain();
    const before = await host.fold({ journal });
    for (
      const changed of [
        { ...proposal, input: { a: 1 } },
        { ...proposal, tool: { ...tool, binding: "other" } },
        { ...proposal, tool: { ...tool, name: "other" } },
      ]
    ) {
      assertEquals(await host.propose(changed), {
        status: "conflict",
        recorded: { tool, inputHash: await inputHash(input) },
        inputHash: await inputHash(changed.input),
      });
    }
    assertEquals(await host.fold({ journal }), before);
    assertEquals((await host.ledger(journal)).map((row) => row.operationId), [original.operationId]);
    assertEquals(sink.total(), 1);
  }));

Deno.test("effect declaration, tool availability and caps are checked before opening a gate", () =>
  withEffects(
    async ({ host, sink, setTime }) => {
      const absent = await create(host, "absent", { missing: {} });
      await refused(host, request(absent, "undeclared", "absent"), "Effect is not declared: sink");
      await refused(host, {
        ...request(absent, "prototype", "absent"),
        tool: { ...tool, name: "constructor" },
      }, "Effect is not declared: constructor");
      await refused(host, {
        ...request(absent, "unavailable", "absent"),
        tool: { ...tool, name: "missing" },
      }, "Effect tool is unavailable: missing");

      const max = await create(host, "max", { sink: { max: 1 } });
      const failed = accept(await host.propose(request(max, "first", "max")));
      assertEquals(failed.stage, "intent");
      await host.drain();
      const [failure] = await outcomes(host, "max");
      assertEquals([failure.status, failure.reason], ["failed", "Error: Fake sink failed before delivery"]);
      assertEquals(sink.count(failed.operationId), 0);
      await refused(host, request(max, "second", "max"), "Effect max cap reached");

      const scope = await create(host, "scope", { sink: { perScope: 1 } });
      const scoped = {
        ...request(scope, "first", "scope"),
        key: key("first", "scope", { name: "s", id: "a/b" }),
      };
      assertEquals(accept(await host.propose(scoped)).stage, "intent");
      await refused(
        host,
        { ...scoped, key: key("second", "scope", { name: "s", id: "a/b" }) },
        "Effect perScope cap reached",
      );
      assertEquals(
        accept(
          await host.propose({
            ...scoped,
            key: key("third", "scope", { name: "s", id: "a%2Fb" }),
          }),
        ).stage,
        "intent",
      );

      const caps = { sink: { perSubject: { max: 1, windowMs: 30 } } };
      const first = await create(host, "first", caps, "shared");
      const second = await create(host, "second", caps, "shared");
      const separate = await create(host, "separate", caps, "separate");
      const missing = await create(host, "missing", caps);
      await refused(
        host,
        request(missing, "absent", "missing"),
        "Effect perSubject cap requires a bead subject",
      );
      assertEquals(accept(await host.propose(request(first, "initial", "first"))).stage, "intent");
      assertEquals(accept(await host.propose(request(separate, "initial", "separate"))).stage, "intent");
      setTime(129);
      assertEquals(await claim(host, "second"), second + 1);
      await refused(host, request(second + 1, "inside-window", "second"), "Effect perSubject cap reached");
      setTime(130);
      assertEquals(
        accept(await host.propose(request(second + 1, "outside-window", "second"))).stage,
        "intent",
      );
      await host.drain();
      assertEquals(sink.total(), 5);
      assertEquals((await host.ledger("scope")).map((row) => row.key.at(-1)?.name), [
        "first",
        "second",
        "third",
      ]);
    },
    {},
    { failOnce: true },
  ));

Deno.test("effect gates record approval or decline and recheck caps on approval", () =>
  withEffects(async ({ host, sink }) => {
    const epoch = await create(host, journal, { sink: { max: 1 } });
    const first = { ...request(epoch), approval: "always" as const };
    const second = { ...first, key: key("second") };
    const third = { ...first, key: key("third") };
    await rejects(
      () => host.propose({ ...first, approval: "unknown" as "always" }),
      "invalid",
      "Invalid effect approval mode",
    );
    const firstResult = await host.propose(first);
    const firstGate = gate(firstResult);
    const secondGate = gate(await host.propose(second));
    const thirdGate = gate(await host.propose(third));
    assertEquals(await host.propose(first), { ...firstResult, status: "existing" });
    assertEquals(sink.total(), 0);
    await host.answer({ gateId: thirdGate, status: "declined", by: "operator" });
    await host.answer({ gateId: firstGate, status: "done", by: "operator" });
    await host.answer({ gateId: secondGate, status: "done", by: "operator" });
    await host.drain();
    assertEquals((await host.ledger(journal)).map((row) => row.stage), ["done", "refused", "done"]);
    const recorded = await outcomes(host);
    assertEquals(recorded.length, 3);
    assertEquals(
      new Map(recorded.map(({ key, status, reason }) => [key[1].name, [status, reason]])),
      new Map([
        ["third", ["declined", undefined]],
        ["send", ["done", undefined]],
        ["second", ["refused", "Effect max cap reached"]],
      ]),
    );
    assertEquals(sink.count(accept(firstResult).operationId), 1);
    assertEquals(sink.total(), 1);
  }));

Deno.test("policy throws and undefined verdicts gate an effect", () =>
  withEffects(async ({ host, sink }) => {
    const epoch = await create(host);
    gate(await host.propose(request(epoch, "throw")));
    gate(await host.propose(request(epoch, "undefined")));
    const allowed = accept(await host.propose(request(epoch, "allow")));
    assertEquals(allowed.stage, "intent");
    await host.drain();
    assertEquals(sink.count(allowed.operationId), 1);
    assertEquals(sink.total(), 1);
  }, {
    policy({ key }) {
      switch (key.at(-1)?.name) {
        case "throw":
          throw new Error("Policy unavailable");
        case "allow":
          return "allow";
        default:
          return undefined;
      }
    },
  }));

Deno.test("approvedBy requires a done ask in the same journal with the whole fingerprint", () =>
  withEffects(
    async ({ host, sink, setTime }) => {
      const epoch = await create(host, journal, { sink: {}, alternative: {} });
      async function ask(name: string, timeoutMs?: number, bead = journal, askEpoch = epoch) {
        return await host.ask({
          journal: bead,
          epoch: askEpoch,
          key: key(name, bead),
          question: name,
          about: { tool, input },
          ...(timeoutMs === undefined ? {} : { timeoutMs }),
        });
      }
      const approved = await ask("approved");
      const declined = await ask("declined");
      await ask("timeout", 2);
      const foreignEpoch = await create(host, "foreign");
      const foreign = await ask("foreign-approval", undefined, "foreign", foreignEpoch);
      await host.answer({
        gateId: approved.gateId,
        status: "done",
        by: "operator",
        value: { approved: true },
      });
      await host.answer({ gateId: declined.gateId, status: "declined", by: "operator" });
      await host.answer({ gateId: foreign.gateId, status: "done", by: "operator" });
      setTime(102);
      await host.tick();
      const [done, no, timeout] = await outcomes(host);
      const [foreignOutcome] = await outcomes(host, "foreign");
      assertEquals([done.status, no.status, timeout.status], ["done", "declined", "timeout"]);

      const accepted = accept(
        await host.propose({
          ...request(epoch),
          input: { a: null, b: [1, 2] },
          tool: { name: "sink", binding: { a: 1, b: 2 } },
          approval: "always",
          approvedBy: done.outcomeId,
        }),
      );
      assertEquals([accepted.stage, accepted.gateId], ["intent", undefined]);
      for (
        const proposal of [
          { ...request(epoch, "input"), approvedBy: done.outcomeId, input: 1 },
          { ...request(epoch, "binding"), approvedBy: done.outcomeId, tool: { ...tool, binding: "wrong" } },
          { ...request(epoch, "tool"), approvedBy: done.outcomeId, tool: { ...tool, name: "alternative" } },
          { ...request(epoch, "no"), approvedBy: no.outcomeId },
          { ...request(epoch, "expired"), approvedBy: timeout.outcomeId },
          { ...request(epoch, "foreign"), approvedBy: foreignOutcome.outcomeId },
        ]
      ) {
        await refused(host, proposal, "Approval does not match the effect");
      }
      const effectOutcome = (await outcomes(host)).find(({ key: outcomeKey }) =>
        outcomeKey[1].name === "send"
      );
      assert(effectOutcome);
      await refused(
        host,
        { ...request(epoch, "effect"), approvedBy: effectOutcome.outcomeId },
        "Approval does not match the effect",
      );
      await host.drain();
      assertEquals(sink.count(accepted.operationId), 1);
      assertEquals(sink.total(), 1);
    },
    { policy: () => "ask" },
    {},
    (sink) => [sink, { ...sink, name: "alternative" }],
  ));

Deno.test("ask replay keeps its deadline across reclaims and the first answer wins", () =>
  withEffects(async ({ host, setTime, reopen }) => {
    const epoch = await create(host);
    const ask: AskRequest = {
      journal,
      epoch,
      key: key("ask"),
      question: { z: "approve?", a: true },
      to: "alice",
      timeoutMs: 30,
      about: { tool, input },
    };
    const opened = await host.ask(ask);
    assertEquals(opened.status, "new");
    for (
      const changed of [
        { ...ask, question: "different" },
        { ...ask, to: "bob" },
        { ...ask, timeoutMs: 31 },
        { ...ask, about: { tool, input: "different" } },
      ]
    ) {
      assertEquals(await host.ask(changed), { ...opened, status: "conflict" });
    }
    const hold = { journal, epoch, key: ask.key, held: true };
    assertEquals(await host.hold(hold), { stage: "held" });
    assertEquals(await host.hold(hold), { stage: "held" });
    setTime(111);
    const other = reopen();
    try {
      const newEpoch = await claim(other);
      await rejects(
        () => host.hold({ ...hold, held: false }),
        "stale-epoch",
        `Epoch ${epoch} is stale for journal ${journal}`,
      );
      await rejects(
        () => other.hold({ ...hold, epoch: newEpoch, key: key("missing") }),
        "not-found",
        "Unknown request",
      );
      assertEquals(
        await other.ask({
          ...ask,
          epoch: newEpoch,
          question: { a: true, z: "approve?" },
        }),
        { ...opened, status: "existing" },
      );
      setTime(129);
      assertEquals(await outcomes(other), []);
      setTime(130);
      await other.tick();
      const [expired] = await outcomes(other);
      assertEquals([expired.key, expired.status], [ask.key, "timeout"]);
      assertEquals(await other.hold({ ...hold, epoch: newEpoch }), { stage: "done" });
      await rejects(
        () => other.answer({ gateId: opened.gateId, status: "done", by: "alice" }),
        "invalid",
        `Gate has already been answered: ${opened.gateId}`,
      );

      const waitingKey = key("waiting");
      const waiting = await other.ask({ ...ask, epoch: newEpoch, key: waitingKey });
      const waitingHold = { ...hold, key: waitingKey, epoch: newEpoch };
      assertEquals(await other.hold(waitingHold), { stage: "held" });
      assertEquals(await other.hold({ ...waitingHold, held: false }), { stage: "gated" });
      assertEquals(await other.hold(waitingHold), { stage: "held" });
      await rejects(
        () => other.answer({ gateId: waiting.gateId, status: "done", by: "bob" }),
        "invalid",
        `Operator is not the ask recipient: ${waiting.gateId}`,
      );
      await host.answer({ gateId: waiting.gateId, status: "done", value: false, by: "alice" });
      await rejects(
        () => other.answer({ gateId: waiting.gateId, status: "declined", by: "alice" }),
        "invalid",
        `Gate has already been answered: ${waiting.gateId}`,
      );
      await rejects(
        () => other.answer({ gateId: "missing", status: "done", by: "alice" }),
        "not-found",
        "Unknown gate: missing",
      );
      const [first, answered] = await outcomes(host);
      assertEquals(first, expired);
      assertEquals(answered, {
        key: key("waiting"),
        status: "done",
        by: "alice",
        value: false,
        outcomeId: answered.outcomeId,
      });
      assertNotEquals(answered.outcomeId, expired.outcomeId);
      const asks = (await other.fold({ journal })).entries.filter(({ kind }) => kind === "ask");
      assertEquals(asks.map((entry) => entry.payload), [
        { gateId: opened.gateId, question: ask.question, to: "alice" },
        { gateId: waiting.gateId, question: ask.question, to: "alice" },
      ]);
    } finally {
      other.closeDatabase();
    }
  }));

Deno.test("an answer cannot approve an ask past its deadline before tick", () =>
  withEffects(async ({ host, setTime }) => {
    const epoch = await create(host);
    const ask = await host.ask({ journal, epoch, key: key("late"), question: null, timeoutMs: 1 });
    setTime(NaN);
    await rejects(
      () => host.answer({ gateId: ask.gateId, status: "done", by: "operator" }),
      "invalid",
      "Ask answer time must be finite",
    );
    setTime(101);
    await rejects(
      () => host.answer({ gateId: ask.gateId, status: "done", by: "operator" }),
      "invalid",
      `Ask deadline has passed: ${ask.gateId}`,
    );
    await host.tick();
    assertEquals((await outcomes(host)).map(({ status }) => status), ["timeout"]);
  }));

Deno.test("held effect records its answer, resumes once, and withdraws after its hold expires", () =>
  withEffects(async ({ host, sink, setTime, reopen }) => {
    const epoch = await create(host);
    const first = { ...request(epoch), approval: "always" as const };
    const second = { ...first, key: key("withdraw") };
    const accepted = await host.propose(first);
    const firstGate = gate(accepted);
    const secondGate = gate(await host.propose(second));
    const hold = (req: ProposeRequest, held: boolean, holder = host) =>
      holder.hold({ journal, epoch: req.epoch, key: req.key, held });
    await rejects(
      () => hold(first, undefined as unknown as boolean),
      "invalid",
      "Effect hold flag must be boolean",
    );
    assertEquals(await hold(first, true), { stage: "held" });
    assertEquals(await hold(second, true), { stage: "held" });
    await host.answer({ gateId: firstGate, status: "done", by: "operator" });
    await host.answer({ gateId: secondGate, status: "done", by: "operator" });
    await rejects(
      () => host.answer({ gateId: firstGate, status: "declined", by: "operator" }),
      "invalid",
      `Gate has already been answered: ${firstGate}`,
    );
    await host.drain();
    assertEquals(sink.total(), 0);
    assertEquals(await outcomes(host), []);

    setTime(111);
    const other = reopen();
    try {
      const reclaimed = await claim(other);
      assertEquals(await hold({ ...first, epoch: reclaimed }, false, other), { stage: "intent" });
      await other.drain();
      assertEquals(await hold({ ...second, epoch: reclaimed }, true, other), { stage: "held" });
      await other.tick();
      assertEquals((await other.ledger(journal)).map(({ stage }) => stage), ["done", "held"]);
      setTime(112);
      await other.tick();
      assertEquals(await hold({ ...second, epoch: reclaimed }, false, other), { stage: "withdrawn" });
      assertEquals((await outcomes(other)).map(({ status, reason }) => [status, reason]), [
        ["done", undefined],
        ["withdrawn", "Effect hold expired"],
      ]);
      assertEquals(sink.count(accept(accepted).operationId), 1);
      assertEquals(sink.total(), 1);
    } finally {
      try {
        await other.drain();
      } finally {
        other.closeDatabase();
      }
    }
  }, { holdWithdrawMs: 12 }));

function startWorker(args: string[], race = false) {
  return new Deno.Command(Deno.execPath(), {
    args: ["run", "--cached-only", "--allow-read", "--allow-write", "--allow-run", worker, ...args],
    stdin: race ? "piped" : "null",
    stdout: race ? "piped" : "inherit",
    stderr: "inherit",
    signal: AbortSignal.timeout(10_000),
  }).spawn();
}

async function ready(child: Deno.ChildProcess) {
  const output = child.stdout.getReader();
  try {
    assertEquals((await output.read()).value, Uint8Array.of(1));
  } finally {
    output.releaseLock();
  }
}

async function start(child: Deno.ChildProcess) {
  const input = child.stdin.getWriter();
  try {
    await input.write(Uint8Array.of(2));
  } finally {
    await input.close();
  }
}

Deno.test("two processes racing a perSubject cap get one intent and one delivery", () =>
  withEffects(async ({ host, sink, path, sinkPath }) => {
    const beads = ["left", "right"];
    for (const journal of beads) {
      await host.createBead({
        journal,
        effects: { sink: { perSubject: { max: 1, windowMs: 100 } } },
        subject: "shared",
      });
    }
    const children = beads.map((bead) => startWorker([path, sinkPath, bead, "race", "true"], true));
    const exits = Promise.all(children.map((child) => child.status));
    try {
      await Promise.all(children.map(ready));
      await Promise.all(children.map(start));
    } finally {
      assertEquals((await exits).map(({ success }) => success), [true, true]);
    }
    const rows = (await Promise.all(beads.map((bead) => host.ledger(bead)))).flat();
    assertEquals(rows.map(({ stage }) => stage).sort(), ["done", "refused"]);
    const [sent] = rows.filter(({ stage }) => stage === "done");
    const [rejected] = rows.filter(({ stage }) => stage === "refused");
    const [refusal] = await outcomes(host, rejected.journal);
    assertEquals([refusal.status, refusal.reason], ["refused", "Effect perSubject cap reached"]);
    assertEquals(sink.count(sent.operationId), 1);
    assertEquals(sink.count(rejected.operationId), 0);
    assertEquals(sink.total(), 1);
    assertEquals((await outcomes(host, sent.journal)).map(({ status }) => status), ["done"]);
  }));

for (const dedupesById of [true, false]) {
  for (const point of ["effect:after-intent", "effect:after-send"]) {
    Deno.test(`kill recovery at ${point}, deduplicating=${dedupesById}`, () =>
      withEffects(
        async ({ host, sink, path, sinkPath, setTime }) => {
          await host.createBead({ journal, effects: { sink: {} } });
          const child = startWorker([path, sinkPath, journal, point, String(dedupesById)]);
          assertEquals((await child.status).signal, "SIGKILL");

          const [crashed] = await host.ledger(journal);
          const sent = point === "effect:after-send";
          assertEquals(crashed.stage, sent ? "dispatched" : "intent");
          assertEquals(sink.count(crashed.operationId), sent ? 1 : 0);
          assertEquals(await outcomes(host), [], "Current epoch still owns the intent");
          assertEquals(await host.claim({ journal, worker: "test", ttlMs: 10 }), {
            status: "busy",
            holder: "child",
            leaseUntil: 110,
          });
          setTime(110);
          assertEquals(await claim(host), 2);
          await host.tick();
          await host.tick();
          const known = sent || dedupesById;
          assertEquals(await host.ledger(journal), [{ ...crashed, stage: known ? "done" : "unknown" }]);
          const result = await outcomes(host);
          assertEquals(result.length, 1);
          assertEquals(result[0].status, known ? "done" : "unknown");
          assertEquals(result[0].value as Json | undefined, known ? { journal } : undefined);
          assertEquals(result[0].reason, known ? undefined : "Effect delivery could not be confirmed");
          assertEquals(sink.count(crashed.operationId), known ? 1 : 0);
          assertEquals(sink.total(), known ? 1 : 0);
        },
        {},
        { dedupesById, reconcile: true },
      ));
  }
}

Deno.test("an intent is fenced out of dispatch when a reclaim advances its epoch", async () => {
  let reclaim: (() => Promise<number>) | undefined;
  let newEpoch: Promise<number> | undefined;
  await withEffects(async ({ host, sink, setTime, reopen }) => {
    const epoch = await create(host);
    const other = reopen();
    try {
      reclaim = () => {
        setTime(110);
        return claim(other);
      };
      const proposed = accept(await host.propose(request(epoch)));
      assertEquals(proposed.stage, "intent");
      assert(newEpoch);
      assertEquals(await newEpoch, epoch + 1);
      await host.drain();
      assertEquals(sink.count(proposed.operationId), 0);
      assertEquals((await host.ledger(journal))[0].stage, "intent");
      await rejects(
        () => host.propose(request(epoch, "stale")),
        "stale-epoch",
        "Epoch 1 is stale for journal bead",
      );
      await other.tick();
      assertEquals((await outcomes(other)).map(({ status }) => status), ["done"]);
      assertEquals(sink.count(proposed.operationId), 1);
      assertEquals(sink.total(), 1);
    } finally {
      other.closeDatabase();
    }
  }, {
    failpoint(name) {
      if (name === "effect:after-intent") newEpoch = reclaim?.();
    },
  });
});
