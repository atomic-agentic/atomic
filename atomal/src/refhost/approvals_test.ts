import { assert, assertEquals } from "@std/assert";
import { fileURLToPath } from "node:url";
import type { EffectCap, Json, OutcomePayload, ProposeRequest, ProposeResult } from "../host.ts";
import type { HostContext } from "./context.ts";
import { defaultModules, openReferenceHost, type ReferenceHost } from "./sqlite_host.ts";
import { openFakeSink } from "./testing/fake_sink.ts";
import { rejects } from "./testing/fixture.ts";

const tmp = fileURLToPath(new URL("../../.tmp/", import.meta.url));
const worker = fileURLToPath(new URL("./testing/approval_worker.ts", import.meta.url));
const tool = { name: "sink", binding: "target" };
const key = (journal: string, name: string) => [{ name: journal }, { name }];

interface Fixture {
  host: ReferenceHost;
  context: HostContext;
  path: string;
  sinkPath: string;
  sink: ReturnType<typeof openFakeSink>;
  setTime(now: number): void;
}

async function withApprovals(run: (fixture: Fixture) => Promise<void>) {
  await Deno.mkdir(tmp, { recursive: true });
  const dir = await Deno.makeTempDir({ dir: tmp, prefix: "approvals-" });
  const path = `${dir}/journal.db`;
  const sinkPath = `${dir}/sink.db`;
  try {
    const sink = openFakeSink(sinkPath, { name: tool.name, dedupesById: false });
    try {
      let now = 100;
      let context: HostContext | undefined;
      const host = openReferenceHost({
        path,
        now: () => now,
        tools: [sink, { ...sink, name: "other" }],
        policy: () => "allow",
      }, [...defaultModules, {
        name: "observe-approvals",
        open(ctx) {
          context = ctx;
          return { methods: {} };
        },
      }]);
      try {
        assert(context);
        await run({ host, context, path, sinkPath, sink, setTime: (at) => now = at });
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

async function claim(host: ReferenceHost, journal: string): Promise<number> {
  const claim = await host.claim({ journal, worker: "test", ttlMs: 1_000 });
  assertEquals(claim.status, "held");
  assert(claim.status === "held");
  return claim.epoch;
}

function proposal(journal: string, epoch: number, name: string, amountCents = 20): ProposeRequest {
  return { journal, epoch, key: key(journal, name), tool, input: { amountCents } };
}

function expectStage(result: ProposeResult, stage: "gated" | "intent" | "refused") {
  assertEquals(result.status, "new");
  assert(result.status === "new");
  assertEquals(result.stage, stage);
  return result;
}

async function outcome(host: ReferenceHost, journal: string, name: string): Promise<OutcomePayload> {
  const { entries } = await host.fold({ journal });
  const matches = entries.filter((entry) => entry.kind === "outcome" && entry.key[1]?.name === name);
  assertEquals(matches.length, 1, `Outcomes for ${journal}/${name}`);
  return matches[0].payload as unknown as OutcomePayload;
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

async function race({ host, path, sinkPath }: Fixture, cap: EffectCap) {
  const beads = ["first", "second", "third", "fourth"];
  for (const journal of beads) {
    await host.createBead({ journal, subject: "shared", effects: { sink: cap } });
  }
  const cleanup = new AbortController();
  const signal = AbortSignal.any([cleanup.signal, AbortSignal.timeout(15_000)]);
  const children: Deno.ChildProcess[] = [];
  try {
    for (const bead of beads) {
      children.push(new Deno.Command(Deno.execPath(), {
        args: ["run", "--cached-only", "--allow-read", "--allow-write", worker, path, sinkPath, bead],
        stdin: "piped",
        stdout: "piped",
        stderr: "inherit",
        signal,
      }).spawn());
    }
    await Promise.all(children.map(ready));
    await Promise.all(children.map(start));
    assertEquals((await Promise.all(children.map((child) => child.status))).map(({ code }) => code), [
      0,
      0,
      0,
      0,
    ]);
  } finally {
    cleanup.abort();
    await Promise.all(children.map((child) => child.status));
  }
  const ledgers = await Promise.all(beads.map((bead) => host.ledger(bead)));
  assertEquals(ledgers.map((rows) => rows.length), [1, 1, 1, 1]);
  return ledgers.flat();
}

function intents({ context }: Fixture) {
  return context.db.prepare("SELECT count(*) AS total FROM effect_requests WHERE intent_at IS NOT NULL").get()
    ?.total;
}

Deno.test("four processes racing a subject count cap record two intents and two refusals", async () => {
  for (let run = 1; run <= 5; run++) {
    await withApprovals(async (fixture) => {
      const { host, sink } = fixture;
      const rows = await race(fixture, { perSubject: { max: 2, windowMs: 100 } });
      const stages = rows.map(({ stage }) => stage).sort();
      console.log(
        `count race ${run}: intents=${intents(fixture)} deliveries=${sink.total()} stages=${stages}`,
      );
      assertEquals(stages, ["done", "done", "refused", "refused"]);
      assertEquals(intents(fixture), 2);
      assertEquals(sink.total(), 2);
      for (const row of rows) {
        const result = await outcome(host, row.journal, "send");
        if (row.stage === "refused") {
          assertEquals([result.status, result.reason], ["refused", "Effect perSubject cap reached"]);
          assertEquals(sink.count(row.operationId), 0);
        } else {
          assertEquals(result.status, "done");
          assertEquals(sink.count(row.operationId), 1);
        }
      }
    });
  }
});

Deno.test("four processes racing a subject total record two intents and two gates", async () => {
  for (let run = 1; run <= 5; run++) {
    await withApprovals(async (fixture) => {
      const { host, sink } = fixture;
      const rows = await race(fixture, {
        total: { field: "amountCents", perSubject: { approveAbove: 50, windowMs: 100 } },
      });
      const stages = rows.map(({ stage }) => stage).sort();
      console.log(
        `total race ${run}: intents=${intents(fixture)} deliveries=${sink.total()} stages=${stages}`,
      );
      assertEquals(stages, ["done", "done", "gated", "gated"]);
      assertEquals(intents(fixture), 2);
      assertEquals(sink.total(), 2);
      const gates = [];
      for (const row of rows) {
        const entries = (await host.fold({ journal: row.journal })).entries;
        if (row.stage === "gated") {
          assertEquals(sink.count(row.operationId), 0);
          assertEquals(entries.map(({ kind }) => kind), ["proposal"]);
          const replay = await host.propose(proposal(row.journal, 1, "send"));
          assertEquals(replay.status, "existing");
          assert(replay.status === "existing" && replay.gateId);
          gates.push({ gateId: replay.gateId, row });
        } else {
          assertEquals((await outcome(host, row.journal, "send")).status, "done");
          assertEquals(sink.count(row.operationId), 1);
        }
      }
      const [approved, pending] = gates;
      await host.answer({ gateId: approved.gateId, status: "done", by: "operator" });
      await host.drain();
      assertEquals((await outcome(host, approved.row.journal, "send")).status, "done");
      assertEquals(sink.count(approved.row.operationId), 1);
      assertEquals(sink.count(pending.row.operationId), 0);
      assertEquals((await host.ledger(pending.row.journal)).map(({ stage }) => stage), ["gated"]);
      assertEquals(intents(fixture), 3);
      assertEquals(sink.total(), 3);
      console.log(`total race ${run} after approval: intents=${intents(fixture)} deliveries=${sink.total()}`);
    });
  }
});

Deno.test("approval rechecks the subject count cap before charging a gated effect", () =>
  withApprovals(async (fixture) => {
    const { host, sink } = fixture;
    const effects = { sink: { perSubject: { max: 1, windowMs: 100 } } };
    for (const journal of ["waiting", "sent"]) {
      await host.createBead({ journal, subject: "shared", effects });
    }
    const waiting = proposal("waiting", await claim(host, "waiting"), "send");
    const gated = expectStage(await host.propose({ ...waiting, approval: "always" }), "gated");
    assert(gated.gateId);
    const sent = expectStage(
      await host.propose(proposal("sent", await claim(host, "sent"), "send")),
      "intent",
    );
    await host.answer({ gateId: gated.gateId, status: "done", by: "operator" });
    await host.drain();
    const result = await outcome(host, waiting.journal, "send");
    assertEquals([result.status, result.reason], ["refused", "Effect perSubject cap reached"]);
    assertEquals(intents(fixture), 1);
    assertEquals(sink.count(sent.operationId), 1);
    assertEquals(sink.count(gated.operationId), 0);
  }));

Deno.test("the bead total gates the second proposal and excludes unapproved proposals", () =>
  withApprovals(async (fixture) => {
    const { host, sink } = fixture;
    const journal = "bead";
    await host.createBead({
      journal,
      effects: { sink: { total: { field: "amountCents", approveAbove: 50 } } },
    });
    const epoch = await claim(host, journal);
    const first = expectStage(await host.propose(proposal(journal, epoch, "first", 30)), "intent");
    const second = expectStage(await host.propose(proposal(journal, epoch, "second", 30)), "gated");
    assert(second.gateId);
    const third = expectStage(await host.propose(proposal(journal, epoch, "third", 20)), "intent");
    await host.drain();
    assertEquals(intents(fixture), 2);
    assertEquals([first, second, third].map(({ operationId }) => sink.count(operationId)), [1, 0, 1]);
  }));

Deno.test("a subject total includes earlier intents by tool and expires them at the window boundary", () =>
  withApprovals(async ({ host, setTime }) => {
    const subject = "shared";
    const effects = {
      sink: { total: { field: "amountCents", perSubject: { approveAbove: 50, windowMs: 20 } } },
    };
    await host.createBead({ journal: "earlier", subject, effects: { sink: {} } });
    const earlier = await claim(host, "earlier");
    expectStage(await host.propose(proposal("earlier", earlier, "send", 40)), "intent");
    await host.createBead({ journal: "later", subject, effects });
    const later = await claim(host, "later");
    setTime(119);
    await host.createBead({ journal: "unrelated", subject: "other", effects: { sink: {} } });
    const unrelated = await claim(host, "unrelated");
    expectStage(await host.propose(proposal("unrelated", unrelated, "send", 60)), "intent");
    await host.createBead({ journal: "other-tool", subject, effects: { other: {} } });
    const other = proposal("other-tool", await claim(host, "other-tool"), "send", 60);
    expectStage(await host.propose({ ...other, tool: { ...tool, name: "other" } }), "intent");
    expectStage(await host.propose(proposal("later", later, "within")), "gated");
    setTime(120);
    expectStage(await host.propose(proposal("later", later, "expired")), "intent");
  }));

Deno.test("earlier intents with an unknown amount require approval", () =>
  withApprovals(async ({ host }) => {
    const subject = "shared";
    await host.createBead({ journal: "earlier", subject, effects: { sink: {} } });
    const earlier = proposal("earlier", await claim(host, "earlier"), "send");
    expectStage(await host.propose({ ...earlier, input: {} }), "intent");
    await host.createBead({
      journal: "later",
      subject,
      effects: { sink: { total: { field: "amountCents", perSubject: { approveAbove: 50, windowMs: 20 } } } },
    });
    const later = await claim(host, "later");
    expectStage(await host.propose(proposal("later", later, "send")), "gated");
  }));

Deno.test("a subject total with unreadable ledger input rolls back the proposal", () =>
  withApprovals(async ({ host, context, sink }) => {
    const subject = "shared";
    await host.createBead({ journal: "earlier", subject, effects: { sink: {} } });
    const earlier = await claim(host, "earlier");
    expectStage(await host.propose(proposal("earlier", earlier, "send")), "intent");
    await host.drain();
    context.db.prepare("UPDATE effect_requests SET input = '' WHERE journal = ?").run("earlier");
    const journal = "later";
    await host.createBead({
      journal,
      subject,
      effects: { sink: { total: { field: "amountCents", perSubject: { approveAbove: 50, windowMs: 20 } } } },
    });
    const epoch = await claim(host, journal);
    await rejects(
      () => host.propose(proposal(journal, epoch, "send")),
      "unavailable",
      "SQLite transaction failed: SyntaxError: Unexpected end of JSON input",
    );
    assertEquals(await host.ledger(journal), []);
    assertEquals((await host.fold({ journal })).entries, []);
    assertEquals(sink.total(), 1);
  }));

Deno.test("bead totals above the safe integer range still require approval", () =>
  withApprovals(async ({ host }) => {
    const journal = "bead";
    const max = Number.MAX_SAFE_INTEGER;
    await host.createBead({
      journal,
      effects: { sink: { total: { field: "amountCents", approveAbove: max } } },
    });
    const epoch = await claim(host, journal);
    expectStage(await host.propose(proposal(journal, epoch, "first", max)), "intent");
    expectStage(await host.propose(proposal(journal, epoch, "second", 1)), "gated");
  }));

Deno.test("invalid total declarations and input amounts refuse before intent", () =>
  withApprovals(async (fixture) => {
    const { host, sink } = fixture;
    const total = { field: "amountCents", approveAbove: 50 };
    const cases: { total: unknown; input: Json; subject?: string; reason: string }[] = [
      { total: null, input: { amountCents: 0 }, reason: "Invalid total approval threshold" },
      { total: { approveAbove: 50 }, input: {}, reason: "Invalid total approval threshold" },
      {
        total: { ...total, approveAbove: -1 },
        input: { amountCents: 0 },
        reason: "Invalid total approval threshold",
      },
      {
        total: { ...total, perSubject: { approveAbove: 50, windowMs: 0 } },
        input: { amountCents: 0 },
        subject: "shared",
        reason: "Invalid perSubject total approval threshold",
      },
      {
        total: { ...total, perSubject: { approveAbove: 50, windowMs: 10 } },
        input: { amountCents: 0 },
        reason: "Effect perSubject total requires a bead subject",
      },
      ...[{}, { amountCents: "20" }, { amountCents: -1 }, { amountCents: 0.5 }, {
        amountCents: Number.MAX_SAFE_INTEGER + 1,
      }].map((input) => ({
        total,
        input: input as Json,
        reason: "Effect total field must be a nonnegative safe integer: amountCents",
      })),
    ];
    for (const [index, { total, input, subject, reason }] of cases.entries()) {
      const journal = `invalid-${index}`;
      await host.createBead({ journal, subject, effects: { sink: { total: total as EffectCap["total"] } } });
      const request = { ...proposal(journal, await claim(host, journal), "send"), input };
      expectStage(await host.propose(request), "refused");
      const result = await outcome(host, journal, "send");
      assertEquals([result.status, result.reason], ["refused", reason]);
    }
    assertEquals(intents(fixture), 0);
    assertEquals(sink.total(), 0);
  }));

Deno.test("an answered ask approves only the same tool, binding and input in its journal", () =>
  withApprovals(async (fixture) => {
    const { host, sink, setTime } = fixture;
    const journal = "bead";
    const total = { field: "amountCents", approveAbove: 0 };
    await host.createBead({ journal, effects: { sink: { total }, other: { total } } });
    await host.createBead({ journal: "foreign", effects: { sink: { total } } });
    const epoch = await claim(host, journal);
    const foreignEpoch = await claim(host, "foreign");
    const request = proposal(journal, epoch, "send");
    const about = { tool, input: request.input };
    for (
      const [name, bead, askEpoch] of [
        ["approved", journal, epoch],
        ["declined", journal, epoch],
        ["timeout", journal, epoch],
        ["foreign", "foreign", foreignEpoch],
      ] as const
    ) {
      const ask = await host.ask({
        journal: bead,
        epoch: askEpoch,
        key: key(bead, name),
        question: name,
        about,
        ...(name === "timeout" ? { timeoutMs: 2 } : {}),
      });
      if (name !== "timeout") {
        await host.answer({
          gateId: ask.gateId,
          status: name === "declined" ? "declined" : "done",
          by: "operator",
        });
      }
    }
    setTime(102);
    await host.tick();
    const [approved, declined, expired, foreign] = await Promise.all([
      outcome(host, journal, "approved"),
      outcome(host, journal, "declined"),
      outcome(host, journal, "timeout"),
      outcome(host, "foreign", "foreign"),
    ]);
    assertEquals([approved.status, declined.status, expired.status, foreign.status], [
      "done",
      "declined",
      "timeout",
      "done",
    ]);
    const approvedBy = approved.outcomeId;
    const sent = expectStage(await host.propose({ ...request, approvedBy }), "intent");
    for (
      const [name, change] of [
        ["changed-input", { input: { amountCents: 21 }, approvedBy }],
        ["changed-binding", { tool: { ...tool, binding: "different" }, approvedBy }],
        ["changed-tool", { tool: { ...tool, name: "other" }, approvedBy }],
        ["declined-ask", { approvedBy: declined.outcomeId }],
        ["expired-ask", { approvedBy: expired.outcomeId }],
        ["foreign-ask", { approvedBy: foreign.outcomeId }],
      ] as const
    ) {
      const rejected = expectStage(
        await host.propose({ ...request, key: key(journal, name), ...change }),
        "refused",
      );
      const result = await outcome(host, journal, name);
      assertEquals([result.status, result.reason], ["refused", "Approval does not match the effect"]);
      assertEquals(sink.count(rejected.operationId), 0);
    }
    await host.drain();
    assertEquals(sink.count(sent.operationId), 1);
    assertEquals(sink.total(), 1);
    assertEquals(intents(fixture), 1);
  }));

Deno.test("replaying an approved effect gate with changed input or binding conflicts without a write", () =>
  withApprovals(async ({ host, sink }) => {
    const journal = "bead";
    await host.createBead({ journal, effects: { sink: {} } });
    const request = proposal(journal, await claim(host, journal), "send");
    const gated = expectStage(await host.propose({ ...request, approval: "always" }), "gated");
    assert(gated.gateId);
    await host.answer({ gateId: gated.gateId, status: "done", by: "operator" });
    await host.drain();
    assertEquals((await outcome(host, journal, "send")).status, "done");
    const { entries } = await host.fold({ journal });
    const [row] = await host.ledger(journal);
    const recorded = { tool, inputHash: row.inputHash };
    const inputConflict = await host.propose({ ...request, input: { amountCents: 21 } });
    assertEquals(inputConflict.status, "conflict");
    assert(inputConflict.status === "conflict");
    assertEquals(inputConflict.recorded, recorded);
    assert(inputConflict.inputHash !== row.inputHash);
    assertEquals(await host.propose({ ...request, tool: { ...tool, binding: "different" } }), {
      status: "conflict",
      recorded,
      inputHash: row.inputHash,
    });
    await host.drain();
    assertEquals((await host.fold({ journal })).entries, entries);
    assertEquals(await host.ledger(journal), [row]);
    assertEquals(sink.total(), 1);
  }));

Deno.test("propose uses NORMAL and dispatch claim and operator answer use FULL", () =>
  withApprovals(async ({ host, context, sink }) => {
    const { db } = context;
    const mode = () => db.prepare("PRAGMA synchronous").get()?.synchronous;
    const writes: [unknown, unknown][] = [];
    db.function("observe_sync", (operation) => {
      writes.push([operation, mode()]);
      return null;
    });
    db.exec(`
      CREATE TEMP TRIGGER observe_propose AFTER INSERT ON effect_requests
        BEGIN SELECT observe_sync('propose'); END;
      CREATE TEMP TRIGGER observe_dispatch AFTER UPDATE OF dispatcher ON effect_requests
        BEGIN SELECT observe_sync('dispatch'); END;
      CREATE TEMP TRIGGER observe_outcome AFTER UPDATE OF outcome_id ON effect_requests
        BEGIN SELECT observe_sync('outcome'); END;
      CREATE TEMP TRIGGER observe_answer AFTER UPDATE OF status ON request_gates
        BEGIN SELECT observe_sync('answer'); END;
    `);
    const journal = "bead";
    await host.createBead({ journal, effects: { sink: {} } });
    const epoch = await claim(host, journal);
    assertEquals(mode(), 1);
    expectStage(await host.propose(proposal(journal, epoch, "send")), "intent");
    await host.drain();
    assertEquals(writes, [["propose", 1], ["dispatch", 2], ["outcome", 1]]);
    assertEquals(sink.total(), 1);
    assertEquals(mode(), 1);
    const ask = await host.ask({ journal, epoch, key: key(journal, "ask"), question: "Approve?" });
    await host.answer({ gateId: ask.gateId, status: "done", by: "operator" });
    assertEquals(writes.slice(3), [["answer", 2]]);
    assertEquals(mode(), 1);
  }));
