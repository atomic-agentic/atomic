import { assert, assertEquals, assertRejects } from "@std/assert";
import {
  type AppendEntry,
  type AskRequest,
  type CommandRequest,
  type EffectDeclarations,
  type Host,
  HOST_PROTOCOL,
  HostError,
  type HostErrorCode,
  type HostKind,
  type JournalEntry,
  type Json,
  type Key,
  type Operator,
  type OperatorCommandRequest,
  type OutcomePayload,
  type ProposalPayload,
  type ProposeRequest,
  type SignalPayload,
} from "../host.ts";

export interface HostUnderTest {
  host: Host & Operator;
  /** Open another connection to the same store. */
  open(): Promise<Host & Operator>;
  setNow?(ms: number): void;
  /** Close every connection opened through this fixture. */
  close(): Promise<void>;
}

type Group =
  | "journal"
  | "claims"
  | "timers"
  | "signals"
  | "commands"
  | "effects"
  | "asks"
  | "reads"
  | "turns";
type Options = { channels?: Record<string, { from: string[] }> };

export interface HostFactory {
  name: string;
  /** For effects, register a fake tool named "conformance-tool" that accepts the fixture's JSON. */
  create(opts: Options): Promise<HostUnderTest>;
  /** A group absent from this set is registered with `ignore`. */
  serves: ReadonlySet<Group>;
}

const journal = "conformance";
const key: Key = [{ name: journal }, { name: "scope", id: "a/b" }, { name: "step", attempt: 0 }];
const waitMs = 2_000;
const quietMs = 60;
const tool = { name: "conformance-tool", binding: { sink: "fixture" } };
const channels = { inbox: { from: ["trigger"] }, other: { from: ["trigger"] } };
const signalRequest = { journal, key: [...key, { name: "inbox" }], channel: "inbox" };

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function rejects(call: () => Promise<unknown>, code: HostErrorCode): Promise<void> {
  assertEquals((await assertRejects(call, HostError)).code, code);
}

async function held(host: Host, worker: string, ttlMs: number, id = journal) {
  const claim = await host.claim({ journal: id, worker, ttlMs });
  assert(claim.status === "held", `Expected a held claim, got ${claim.status}`);
  return claim;
}

async function createClaim(
  host: Host & Operator,
  id = journal,
  effects: EffectDeclarations = {},
): Promise<number> {
  await host.createBead({ journal: id, effects });
  return (await held(host, "first", 10_000, id)).epoch;
}

async function expire(fixture: HostUnderTest, leaseUntil: number, ttlMs: number): Promise<void> {
  if (fixture.setNow) fixture.setNow(leaseUntil + 1);
  else await delay(ttlMs + 20);
}

function state(value: Json, at = key): AppendEntry {
  return { key: at, kind: "state", payload: { value } };
}

function append(host: Host, epoch: number, ...entries: AppendEntry[]) {
  return host.append({ journal, epoch, entries });
}

function assertEntry(entry: JournalEntry, expected: Omit<JournalEntry, "seq">): void {
  assert(Number.isFinite(entry.seq) && entry.seq >= 1);
  assertEquals(entry, { ...expected, seq: entry.seq });
}

export function hostConformance(factory: HostFactory): void {
  function test(
    group: Group,
    behavior: string,
    run: (fixture: HostUnderTest, context: Deno.TestContext) => Promise<void>,
    options: Options = {},
  ): void {
    Deno.test({
      name: `${factory.name}: ${group}: ${behavior}`,
      ignore: !factory.serves.has(group),
      async fn(context) {
        const fixture = await factory.create(options);
        try {
          await run(fixture, context);
        } finally {
          await fixture.close();
        }
      },
    });
  }

  test("journal", "sequences increase in append order within each journal", async ({ host }) => {
    const epoch = await createClaim(host);
    const other = "other";
    const otherEpoch = await createClaim(host, other);
    const first = [state({ nested: ["a", null, { text: '"quoted"' }] }), state([true, 2])];
    const last = state(null);
    const batch = await append(host, epoch, ...first);
    const otherState = state("separate", [{ name: other }, { name: "step" }]);
    const foreign = await host.append({ journal: other, epoch: otherEpoch, entries: [otherState] });
    const tail = await append(host, epoch, last);
    const written = [...batch.entries, ...tail.entries];
    assertEquals(batch.entries.length, first.length);
    assertEquals(tail.entries.length, 1);
    assertEquals(foreign.entries.length, 1);
    const expected = [...first, last];
    for (const [index, { entry, existing }] of written.entries()) {
      assertEquals(existing, false);
      assertEntry(entry, { journal, epoch, ...expected[index] });
      if (index > 0) assert(entry.seq > written[index - 1].entry.seq);
    }
    const foreignEntry = foreign.entries[0].entry;
    assertEquals(foreign.entries[0].existing, false);
    assertEntry(foreignEntry, { journal: other, epoch: otherEpoch, ...otherState });

    assertEquals(await host.fold({ journal }), {
      journal,
      epoch,
      head: written[2].entry.seq,
      entries: written.map(({ entry }) => entry),
    });
    assertEquals(await host.fold({ journal: other }), {
      journal: other,
      epoch: otherEpoch,
      head: foreignEntry.seq,
      entries: [foreignEntry],
    });
  });

  test("journal", "an invalid entry rolls back the whole batch", async ({ host }) => {
    const epoch = await createClaim(host);
    await rejects(() => append(host, epoch, state(1), state(2, [{ name: "other" }])), "invalid");
    assertEquals(await host.fold({ journal }), { journal, epoch, head: 0, entries: [] });
  });

  test("journal", "keyed kinds return the first entry while state repeats", async ({ host }) => {
    const epoch = await createClaim(host);
    const first: AppendEntry[] = [
      { key, kind: "read", payload: { value: "first" } },
      { key, kind: "settle", payload: { status: "done", output: "first" } },
      { key, kind: "error", payload: { name: "Error", message: "first" } },
      { key, kind: "admission", payload: { child: "step" } },
      state("first"),
    ];
    const repeats: AppendEntry[] = [
      { key, kind: "read", payload: { value: "repeat" } },
      { key, kind: "settle", payload: { status: "failed", output: "repeat" } },
      { key, kind: "error", payload: { name: "Error", message: "repeat" } },
      first[3],
      state("repeat"),
    ];
    const original = (await append(host, epoch, ...first)).entries;
    const repeated = (await append(host, epoch, ...repeats)).entries;
    assertEquals(original.length, first.length);
    assertEquals(repeated.length, repeats.length);
    for (const [index, { entry, existing }] of original.entries()) {
      assertEquals(existing, false);
      assertEntry(entry, { journal, epoch, ...first[index] });
    }
    for (const [index, repeat] of repeated.entries()) {
      const entry = original[index].entry;
      if (entry.kind === "state") {
        assertEquals(repeat.existing, false);
        assertEntry(repeat.entry, { journal, epoch, ...repeats[index] });
        assert(repeat.entry.seq > entry.seq);
      } else {
        assertEquals(repeat, { existing: true, entry });
      }
    }

    const newAttempt = { ...first[0], key: [...key.slice(0, -1), { name: "step", attempt: 1 }] };
    const { entries: [distinct] } = await append(host, epoch, newAttempt);
    assertEquals(distinct.existing, false);
    assertEntry(distinct.entry, { journal, epoch, ...newAttempt });
    assertEquals((await host.fold({ journal })).entries, [
      ...original.map(({ entry }) => entry),
      repeated[4].entry,
      distinct.entry,
    ]);
  });

  test("journal", "delivery is keyed by the answered sequence", async ({ host }) => {
    const epoch = await createClaim(host);
    const { entries: [first, second] } = await append(host, epoch, state(1), state(2));
    const delivery: AppendEntry = { key, kind: "delivery", payload: { sets: [] }, answers: first.entry.seq };
    const otherAnswer = { ...delivery, answers: second.entry.seq };
    const { entries } = await append(
      host,
      epoch,
      delivery,
      {
        ...delivery,
        key: [...key, { name: "other" }],
        payload: { sets: [{ key: [{ name: journal }, { name: "state" }], value: "repeat" }] },
      },
      otherAnswer,
    );
    assertEquals(entries.length, 3);
    assertEquals(entries[0].existing, false);
    assertEntry(entries[0].entry, { journal, epoch, ...delivery });
    assertEquals(entries[1], { existing: true, entry: entries[0].entry });
    assertEquals(entries[2].existing, false);
    assertEntry(entries[2].entry, { journal, epoch, ...otherAnswer });
    assertEquals((await host.fold({ journal })).entries, [
      first.entry,
      second.entry,
      entries[0].entry,
      entries[2].entry,
    ]);
  });

  test("journal", "append refuses host kinds, malformed keys, and invalid answers", async ({ host }) => {
    const epoch = await createClaim(host);
    const hostEntries: [HostKind, Json][] = [
      ["proposal", { tool, inputHash: "hash", operationId: "operation" }],
      ["ask", { gateId: "gate", question: "Proceed?" }],
      ["outcome", { status: "done", outcomeId: "outcome", value: true }],
      ["timer", { fireAt: 1_000 }],
      ["signal", { channel: "inbox", messages: ["message"], cursor: 1 }],
      ["command", { command: "cancel", from: "renderer" }],
      ["turn", {
        status: "completed",
        threadId: "thread",
        turnId: "turn",
        baseCommit: "a".repeat(40),
        commit: "b".repeat(40),
        output: "finished",
        usage: { inputTokens: 1, outputTokens: 1 },
      }],
    ];
    for (const [kind, payload] of hostEntries) {
      await rejects(
        () => append(host, epoch, { key, kind: kind as AppendEntry["kind"], payload }),
        "invalid",
      );
    }
    await rejects(() => append(host, epoch), "invalid");
    await rejects(() => append(host, epoch, state(1, [])), "invalid");
    await rejects(
      () => append(host, epoch, state(1, [{ name: journal }, { name: "bad", id: 1 as unknown as string }])),
      "invalid",
    );
    const delivery: AppendEntry = { kind: "delivery", key, payload: { sets: [] } };
    await rejects(() => append(host, epoch, delivery), "invalid");

    const other = "other";
    const otherEpoch = await createClaim(host, other);
    const { entries: [foreign] } = await host.append({
      journal: other,
      epoch: otherEpoch,
      entries: [state("foreign", [{ name: other }, { name: "step" }])],
    });
    // There is no entry in the target journal whose sequence could equal the foreign sequence.
    await rejects(() => append(host, epoch, { ...delivery, answers: foreign.entry.seq }), "invalid");
    assertEquals(await host.fold({ journal }), { journal, epoch, head: 0, entries: [] });

    const { entries: [own] } = await append(host, epoch, state("own"));
    await rejects(() => append(host, epoch, { ...state(1), answers: own.entry.seq }), "invalid");
    assertEquals((await host.fold({ journal })).entries, [own.entry]);
  });

  test("journal", "fold reports an empty unclaimed or claimed journal", async ({ host }) => {
    await host.createBead({ journal, effects: {} });
    const unclaimed = { journal, epoch: 0, head: 0, entries: [] };
    assertEquals(await host.fold({ journal }), unclaimed);
    assertEquals(await host.fold({ journal, after: 0 }), unclaimed);
    const { epoch } = await held(host, "first", 10_000);
    const claimed = { ...unclaimed, epoch };
    assertEquals(await host.fold({ journal }), claimed);
    assertEquals(await host.fold({ journal, after: 0 }), claimed);
  });

  test("journal", "recovery returns the latest snapshot and its suffix", async ({ host }) => {
    const epoch = await createClaim(host);
    const { entries: [first, second, third] } = await append(host, epoch, state(1), state(2), state(3));
    await host.snapshot({ journal, epoch, upTo: first.entry.seq, state: { value: 1 } });
    await host.snapshot({ journal, epoch, upTo: second.entry.seq, state: { value: 2 } });
    const head = third.entry.seq;
    assertEquals(await host.fold({ journal }), {
      journal,
      epoch,
      head,
      snapshot: { upTo: second.entry.seq, state: { value: 2 } },
      entries: [third.entry],
    });
    assertEquals(await host.fold({ journal, after: first.entry.seq }), {
      journal,
      epoch,
      head,
      entries: [second.entry, third.entry],
    });
    assertEquals(await host.fold({ journal, after: head }), { journal, epoch, head, entries: [] });
  });

  test(
    "journal",
    "fold wakes for another connection's append and returns empty on timeout",
    async (fixture) => {
      const { host } = fixture;
      const writer = await fixture.open();
      const epoch = await createClaim(writer);
      const started = performance.now();
      let settled = false;
      const waiting = host.fold({ journal, after: 0, waitMs });
      const markSettled = () => {
        settled = true;
      };
      void waiting.then(markSettled, markSettled);
      try {
        await delay(40);
        assertEquals(settled, false, "Fold must wait while the journal is empty");
        const { entries: [{ entry }] } = await append(writer, epoch, state("second connection"));
        assertEquals(await waiting, { journal, epoch, head: entry.seq, entries: [entry] });
        assert(performance.now() - started < waitMs, "Append must wake fold before its timeout");

        const idle = performance.now();
        assertEquals(await host.fold({ journal, after: entry.seq, waitMs: quietMs }), {
          journal,
          epoch,
          head: entry.seq,
          entries: [],
        });
        assert(performance.now() - idle >= quietMs - 5, "An empty fold must wait until its timeout");
      } finally {
        await waiting;
      }
    },
  );

  test("claims", "any live holder is busy and each new claim advances the epoch", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    await host.createBead({ journal, effects: {} });
    const ttlMs = 500;
    const first = await held(host, "first", ttlMs);
    const busy = { status: "busy" as const, holder: "first", leaseUntil: first.leaseUntil };
    assertEquals(await host.claim({ journal, worker: "first", ttlMs }), busy);
    assertEquals(await other.claim({ journal, worker: "second", ttlMs }), busy);
    await expire(fixture, first.leaseUntil, ttlMs);
    const second = await held(other, "second", 10_000);
    assertEquals(second.epoch, first.epoch + 1);
    assert(second.leaseUntil > first.leaseUntil);
    assertEquals((await host.fold({ journal })).epoch, second.epoch);
  });

  test("claims", "reclaim fences stale append, heartbeat, snapshot, and close", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    await host.createBead({ journal, effects: {} });
    const ttlMs = 100;
    const { epoch, leaseUntil } = await held(host, "first", ttlMs);
    const { entries: [{ entry }] } = await append(host, epoch, state("first"));
    await expire(fixture, leaseUntil, ttlMs);
    const current = await held(other, "second", 10_000);

    await rejects(() => append(host, epoch, state("stale")), "stale-epoch");
    await rejects(() => host.heartbeat({ journal, epoch, ttlMs }), "stale-epoch");
    await rejects(() => host.snapshot({ journal, epoch, upTo: entry.seq, state: "stale" }), "stale-epoch");
    await rejects(() => host.close({ journal, epoch, status: "failed", result: null }), "stale-epoch");
    assertEquals(await other.fold({ journal }), {
      journal,
      epoch: current.epoch,
      head: entry.seq,
      entries: [entry],
    });
    assertEquals(await other.claim({ journal, worker: "third", ttlMs }), {
      status: "busy",
      holder: "second",
      leaseUntil: current.leaseUntil,
    });
  });

  test("claims", "a lapsed epoch can heartbeat until another holder reclaims", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    const ttlMs = 500;
    await host.createBead({ journal, effects: {} });
    const { epoch, leaseUntil } = await held(host, "first", ttlMs);
    await expire(fixture, leaseUntil, ttlMs);
    const renewed = await host.heartbeat({ journal, epoch, ttlMs });
    assert(renewed.leaseUntil > leaseUntil);
    assertEquals(await other.claim({ journal, worker: "second", ttlMs }), {
      status: "busy",
      holder: "first",
      leaseUntil: renewed.leaseUntil,
    });
    await expire(fixture, renewed.leaseUntil, ttlMs);
    const current = await held(other, "second", 10_000);
    assertEquals(current.epoch, epoch + 1);
    await rejects(() => host.heartbeat({ journal, epoch, ttlMs }), "stale-epoch");
  });

  test("claims", "close prevents new claims and appends while preserving fold", async (fixture) => {
    const { host } = fixture;
    const epoch = await createClaim(host);
    const { entries: [{ entry }] } = await append(host, epoch, state("before close"));
    await host.close({ journal, epoch, status: "done", result: { finished: true } });
    const other = await fixture.open();
    assertEquals(await other.claim({ journal, worker: "second", ttlMs: 100 }), { status: "closed" });
    await rejects(() => append(host, epoch, state("after close")), "stale-epoch");
    assertEquals(await other.fold({ journal }), { journal, epoch, head: entry.seq, entries: [entry] });
  });

  test("claims", "unknown journals are not found and duplicate creation is invalid", async ({ host }) => {
    await rejects(() => host.claim({ journal, worker: "first", ttlMs: 100 }), "not-found");
    await rejects(() => host.fold({ journal }), "not-found");
    await rejects(() => append(host, 0, state(1)), "not-found");
    await host.createBead({ journal, effects: {} });
    await rejects(() => host.createBead({ journal, effects: {} }), "invalid");
    assertEquals(await host.fold({ journal }), { journal, epoch: 0, head: 0, entries: [] });
  });

  test("claims", "hello negotiates the host protocol version", async ({ host }) => {
    const worker = "first";
    const hello = await host.hello({ protocol: HOST_PROTOCOL, worker });
    assertEquals(hello.protocol, HOST_PROTOCOL);
    await rejects(() => host.hello({ protocol: HOST_PROTOCOL + 1, worker }), "protocol");
  });

  test(
    "timers",
    "first deadline is retained and fires once under the reclaimed epoch",
    async (fixture, t) => {
      const { host } = fixture;
      // Clock support is known only once the fixture opens.
      if (!fixture.setNow) {
        await t.step({ name: "requires an injected clock", ignore: true, fn() {} });
        return;
      }
      fixture.setNow(1_000);
      await host.createBead({ journal, effects: {} });
      const { epoch } = await held(host, "first", 100);
      const request = { journal, epoch, key, durationMs: 200 };
      assertEquals(await host.setTimer(request), { status: "new", fireAt: 1_200 });
      fixture.setNow(1_050);
      assertEquals(await host.setTimer({ ...request, durationMs: 0 }), { status: "existing", fireAt: 1_200 });
      fixture.setNow(1_101);
      const other = await fixture.open();
      const reclaimed = await held(other, "second", 500);
      assertEquals(reclaimed.epoch, epoch + 1);
      await rejects(() => host.setTimer(request), "stale-epoch");
      const replay = { ...request, epoch: reclaimed.epoch };
      assertEquals(await other.setTimer(replay), { status: "existing", fireAt: 1_200 });
      fixture.setNow(1_199);
      assertEquals((await other.fold({ journal, after: 0, waitMs: quietMs })).entries, []);

      fixture.setNow(1_201);
      const fired = await other.fold({ journal, after: 0, waitMs });
      assertEquals(fired.entries.length, 1);
      assertEntry(fired.entries[0], {
        journal,
        epoch: reclaimed.epoch,
        key,
        kind: "timer",
        payload: { fireAt: 1_200 },
      });
      assertEquals(fired.head, fired.entries[0].seq);
      assertEquals(await other.setTimer(replay), { status: "existing", fireAt: 1_200 });
      assertEquals((await host.fold({ journal, after: fired.head, waitMs: quietMs })).entries, []);
    },
  );

  test("timers", "invalid durations leave the timer key unused", async (fixture, t) => {
    const { host } = fixture;
    if (!fixture.setNow) {
      await t.step({ name: "requires an injected clock", ignore: true, fn() {} });
      return;
    }
    fixture.setNow(1_000);
    const epoch = await createClaim(host);
    const request = { journal, epoch, key };
    for (const durationMs of [-1, "100" as unknown as number]) {
      await rejects(() => host.setTimer({ ...request, durationMs }), "invalid");
    }
    assertEquals(await host.setTimer({ ...request, durationMs: 100 }), { status: "new", fireAt: 1_100 });
  });

  test("signals", "post refuses unknown channels and unlisted posters", async ({ host }) => {
    const post = { channel: "inbox", from: "trigger", message: "refused" };
    await rejects(() => host.post({ ...post, channel: "missing" }), "invalid");
    await rejects(() => host.post({ ...post, from: "unlisted" }), "invalid");
    const epoch = await createClaim(host);
    assertEquals(await host.readSignals({ ...signalRequest, epoch }), { recorded: null });
    assertEquals((await host.fold({ journal, after: 0, waitMs: quietMs })).entries, []);
  }, { channels });

  test(
    "signals",
    "a reader receives its backlog and later entries with advancing cursors",
    async (fixture) => {
      const { host } = fixture;
      const poster = await fixture.open();
      const epoch = await createClaim(host);
      const post = { channel: "inbox", from: "trigger" };
      const first = { value: "first" };
      await poster.post({ ...post, message: first });
      await poster.post({ ...post, channel: "other", message: "another channel" });
      await poster.post({ ...post, message: null });

      const request = { ...signalRequest, epoch };
      const { recorded } = await host.readSignals(request);
      assert(recorded, "The first read must record the backlog");
      const signal = (entry: JournalEntry, messages: Json[]) => {
        const { cursor } = entry.payload as unknown as SignalPayload;
        assert(Number.isFinite(cursor));
        assertEntry(entry, {
          journal,
          epoch,
          key: request.key,
          kind: "signal",
          payload: { channel: request.channel, messages, cursor },
        });
        return cursor;
      };
      let cursor = signal(recorded, [first, null]);
      assertEquals(await host.readSignals(request), { recorded: null });
      assertEquals((await host.fold({ journal, after: 0, waitMs })).entries, [recorded]);

      let after = recorded.seq;
      for (const message of [[3, true], "fourth"]) {
        await poster.post({ ...post, message });
        const fold = await host.fold({ journal, after, waitMs });
        assertEquals(fold.entries.length, 1);
        const next = signal(fold.entries[0], [message]);
        assert(next > cursor, "Signal cursor must advance");
        assert(fold.entries[0].seq > after);
        assertEquals(fold.head, fold.entries[0].seq);
        cursor = next;
        after = fold.head;
      }
      assertEquals(await host.readSignals(request), { recorded: null });
      assertEquals((await host.fold({ journal, after, waitMs: quietMs })).entries, []);
    },
    { channels },
  );

  test("signals", "a reader key cannot switch to a different channel", async ({ host }) => {
    const epoch = await createClaim(host);
    const request = { ...signalRequest, epoch };
    assertEquals(await host.readSignals(request), { recorded: null });
    await rejects(() => host.readSignals({ ...request, channel: "other" }), "invalid");
    await host.post({ channel: "inbox", from: "trigger", message: "original channel" });
    const { entries } = await host.fold({ journal, after: 0, waitMs });
    assertEquals(entries.length, 1);
    const { cursor } = entries[0].payload as unknown as SignalPayload;
    assert(Number.isFinite(cursor));
    assertEntry(entries[0], {
      journal,
      epoch,
      key: request.key,
      kind: "signal",
      payload: { channel: "inbox", messages: ["original channel"], cursor },
    });
  }, { channels });

  test("commands", "renderer commands check the epoch and replay their first entry", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    await host.createBead({ journal, effects: {} });
    const ttlMs = 100;
    const { epoch, leaseUntil } = await held(host, "first", ttlMs);
    const request: CommandRequest = { journal, epoch, key, command: "cancel", reason: "finished elsewhere" };
    await rejects(() => host.command({ ...request, epoch: epoch - 1 }), "stale-epoch");
    const first = await host.command(request);
    assertEquals(first.existing, false);
    assertEntry(first.entry, {
      journal,
      epoch,
      key,
      kind: "command",
      payload: { command: "cancel", reason: "finished elsewhere", from: "renderer" },
    });
    assertEquals(await host.command(request), { existing: true, entry: first.entry });

    await expire(fixture, leaseUntil, ttlMs);
    const reclaimed = await held(other, "second", 10_000);
    await rejects(() => host.command(request), "stale-epoch");
    assertEquals(await other.command({ ...request, epoch: reclaimed.epoch }), {
      existing: true,
      entry: first.entry,
    });
    assertEquals((await other.fold({ journal })).entries, [first.entry]);
  });

  test("commands", "operator commands need no claim and repeats make distinct entries", async ({ host }) => {
    await host.createBead({ journal, effects: {} });
    const request: OperatorCommandRequest = { journal, key, command: "pause", from: "operator" };
    const first = await host.command(request);
    const second = await host.command(request);
    for (const { entry, existing } of [first, second]) {
      assertEquals(existing, false);
      assertEntry(entry, {
        journal,
        key,
        epoch: 0,
        kind: "command",
        payload: { command: "pause", from: "operator" },
      });
    }
    assert(second.entry.seq > first.entry.seq);
    assertEquals((await host.fold({ journal })).entries, [first.entry, second.entry]);
  });

  test("commands", "both command forms refuse unknown and closed journals", async ({ host }) => {
    const operator: OperatorCommandRequest = { journal, key, command: "release", from: "operator" };
    const renderer: CommandRequest = { journal, key, command: "cancel", epoch: 0 };
    await rejects(() => host.command(operator), "not-found");
    await rejects(() => host.command(renderer), "not-found");
    const epoch = await createClaim(host);
    await host.close({ journal, epoch, status: "done", result: null });
    await rejects(() => host.command(operator), "invalid");
    await rejects(() => host.command({ ...renderer, epoch }), "stale-epoch");
    assertEquals((await host.fold({ journal })).entries, []);
  });

  test(
    "effects",
    "propose creates one operation, replays it, and reports changed input or binding",
    async ({ host }) => {
      const epoch = await createClaim(host, journal, { [tool.name]: {} });
      const request: ProposeRequest = { journal, epoch, key, tool, input: { value: 1 }, approval: "always" };
      const first = await host.propose(request);
      assert(first.status === "new");
      assert(typeof first.operationId === "string" && first.operationId.length > 0);
      const repeat = await host.propose(request);
      assert(repeat.status === "existing");
      assertEquals(repeat.operationId, first.operationId);

      const { entries } = await host.fold({ journal, after: 0, waitMs });
      const proposal = entries.find((entry) => entry.kind === "proposal");
      assert(proposal, "The journal must record the proposal");
      const { inputHash } = proposal.payload as unknown as ProposalPayload;
      assert(typeof inputHash === "string" && inputHash.length > 0);
      assertEntry(proposal, {
        journal,
        epoch,
        key,
        kind: "proposal",
        payload: { tool, inputHash, operationId: first.operationId },
      });

      const changedInput = await host.propose({ ...request, input: { value: 2 } });
      assert(changedInput.status === "conflict");
      assertEquals(changedInput.recorded, { tool, inputHash });
      assert(typeof changedInput.inputHash === "string" && changedInput.inputHash !== inputHash);
      assertEquals(await host.propose({ ...request, tool: { ...tool, binding: { sink: "other" } } }), {
        status: "conflict",
        recorded: { tool, inputHash },
        inputHash,
      });
      assertEquals((await host.fold({ journal })).entries.filter((entry) => entry.kind === "proposal"), [
        proposal,
      ]);
    },
  );

  test("effects", "propose records a refused outcome for an undeclared tool", async ({ host }) => {
    const epoch = await createClaim(host);
    const result = await host.propose({ journal, epoch, key, tool, input: { value: 1 } });
    assertEquals(result.status, "new");
    const deadline = performance.now() + waitMs;
    let after = 0;
    let outcome: JournalEntry | undefined;
    while (!outcome && performance.now() < deadline) {
      const fold = await host.fold({
        journal,
        after,
        waitMs: Math.max(0, Math.ceil(deadline - performance.now())),
      });
      outcome = fold.entries.find((entry) => entry.kind === "outcome");
      after = fold.head;
    }
    assert(outcome, "An undeclared tool must have a journaled refusal");
    const payload = outcome.payload as unknown as OutcomePayload;
    assertEquals([outcome.journal, outcome.epoch, outcome.key], [journal, epoch, key]);
    assertEquals(payload.status, "refused");
    assert(typeof payload.outcomeId === "string" && payload.outcomeId.length > 0);
  });

  test("asks", "ask opens one gate, reuses it, and reports a changed question", async ({ host }) => {
    const epoch = await createClaim(host);
    const request: AskRequest = { journal, epoch, key, question: "Proceed?" };
    const first = await host.ask(request);
    assert(first.status === "new");
    assert(typeof first.gateId === "string" && first.gateId.length > 0);
    assertEquals(await host.ask(request), { status: "existing", gateId: first.gateId });
    assertEquals(await host.ask({ ...request, question: "Stop?" }), {
      status: "conflict",
      gateId: first.gateId,
    });

    const { entries } = await host.fold({ journal, after: 0, waitMs });
    assertEquals(entries.length, 1);
    assertEntry(entries[0], {
      journal,
      epoch,
      key,
      kind: "ask",
      payload: { gateId: first.gateId, question: request.question },
    });
  });

  test("asks", "the first answer wins and unknown gates return not-found", async (fixture) => {
    const { host } = fixture;
    const operator = await fixture.open();
    const epoch = await createClaim(host);
    const gate = await host.ask({ journal, epoch, key, question: "Proceed?" });
    assert(gate.status === "new");
    const { head } = await host.fold({ journal, after: 0, waitMs });
    assert(head > 0);

    await rejects(
      () => operator.answer({ gateId: "missing-gate", status: "done", by: "operator" }),
      "not-found",
    );
    await operator.answer({ gateId: gate.gateId, status: "done", value: { approved: true }, by: "operator" });
    try {
      await operator.answer({ gateId: gate.gateId, status: "declined", by: "operator" });
    } catch (error) {
      // The interface does not specify the reply to an answer that loses.
      if (!(error instanceof HostError)) throw error;
    }
    const { entries } = await host.fold({ journal, after: head, waitMs });
    assertEquals(entries.length, 1);
    const outcome = entries[0];
    const { outcomeId } = outcome.payload as unknown as OutcomePayload;
    assert(typeof outcomeId === "string" && outcomeId.length > 0);
    assertEntry(outcome, {
      journal,
      epoch,
      key,
      kind: "outcome",
      payload: { status: "done", outcomeId, value: { approved: true }, by: "operator" },
    });
    assertEquals((await host.fold({ journal, after: outcome.seq, waitMs: quietMs })).entries, []);
  });
}
