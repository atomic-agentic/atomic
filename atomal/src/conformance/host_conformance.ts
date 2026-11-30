import { assert, assertEquals, assertRejects, equal } from "@std/assert";
import {
  type AppendEntry,
  type AskPayload,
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
  type ProposeResult,
  type SignalPayload,
} from "../host.ts";

export interface HostUnderTest {
  host: Host & Operator;
  /** Open another connection to the same store. */
  open(): Promise<Host & Operator>;
  setNow?(ms: number): void;
  /** Sends received by the factory's `conformance-tool`, in order, across every connection. */
  deliveries?(): Promise<{ operationId: string; input: Json }[]>;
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
  /**
   * For effects, register an allowed fake `conformance-tool` that accepts the fixture's JSON.
   * To test ask approvals for effects, also register and allow `conformance-other-tool`.
   */
  create(opts: Options): Promise<HostUnderTest>;
  /** A group absent from this set is registered with `ignore`. */
  serves: ReadonlySet<Group>;
  /** Cases of a served group this host is known to fail, by behavior, registered with `ignore`. */
  skip?: ReadonlySet<string>;
}

const journal = "conformance";
const key: Key = [{ name: journal }, { name: "scope", id: "a/b" }, { name: "step", attempt: 0 }];
const waitMs = 2_000;
const quietMs = 60;
const tool = { name: "conformance-tool", binding: { sink: "fixture" } };
const otherTool = { ...tool, name: "conformance-other-tool" };
const toolEffects: EffectDeclarations = { [tool.name]: {} };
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
  subject?: string,
): Promise<number> {
  await host.createBead({ journal: id, effects, ...(subject === undefined ? {} : { subject }) });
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

function requestKey(name: string, id = journal, scope = key[1]): Key {
  return [{ name: id }, scope, { name }];
}

function effectRequest(epoch: number, at = key): ProposeRequest {
  return { journal: at[0].name, epoch, key: at, tool, input: { value: [false, 1] } };
}

function gatedRequest(epoch: number, at = key): ProposeRequest {
  return { ...effectRequest(epoch, at), approval: "always" };
}

function assertId(id: unknown): asserts id is string {
  assert(typeof id === "string" && id.length > 0, "Expected a nonempty id");
}

async function waitForEntry(
  host: Host,
  request: Pick<ProposeRequest, "journal" | "key">,
  kind: HostKind,
  after = 0,
): Promise<JournalEntry> {
  const deadline = performance.now() + waitMs;
  while (performance.now() < deadline) {
    const fold = await host.fold({
      journal: request.journal,
      after,
      waitMs: Math.max(0, Math.ceil(deadline - performance.now())),
    });
    const entry = fold.entries.find((entry) => entry.kind === kind && equal(entry.key, request.key));
    if (entry) return entry;
    after = fold.head;
  }
  throw new Error(`Missing ${kind} entry for ${JSON.stringify(request.key)}`);
}

async function waitForOutcome(
  host: Host,
  request: Pick<ProposeRequest, "journal" | "key" | "epoch">,
  status: OutcomePayload["status"],
  after = 0,
) {
  const entry = await waitForEntry(host, request, "outcome", after);
  const payload = entry.payload as unknown as OutcomePayload;
  assertEquals([entry.journal, entry.epoch], [request.journal, request.epoch]);
  assertEquals(payload.status, status);
  assertId(payload.outcomeId);
  return { entry, payload };
}

function acceptedProposal(result: ProposeResult) {
  assert(result.status === "new", `Expected a new proposal, got ${result.status}`);
  assertId(result.operationId);
  return result;
}

function effectGate(result: ProposeResult) {
  const accepted = acceptedProposal(result);
  const { gateId } = accepted;
  assertEquals(accepted.stage, "gated");
  assertId(gateId);
  return { ...accepted, gateId };
}

async function refusedEffect(host: Host, request: ProposeRequest) {
  const result = acceptedProposal(await host.propose(request));
  assertEquals([result.stage, result.gateId], ["refused", undefined]);
  const { entry } = await waitForOutcome(host, request, "refused");
  assertEquals(
    (await host.fold({ journal: request.journal, after: entry.seq, waitMs: quietMs })).entries,
    [],
  );
  return result;
}

async function sendEffect(host: Host, request: ProposeRequest) {
  const result = acceptedProposal(await host.propose(request));
  await waitForOutcome(host, request, "done");
  return { operationId: result.operationId, input: request.input };
}

export function hostConformance(factory: HostFactory): void {
  function test(
    group: Group | [Group, Group],
    behavior: string,
    run: (fixture: HostUnderTest, context: Deno.TestContext) => Promise<void>,
    options: Options = {},
  ): void {
    const groups = typeof group === "string" ? [group] : group;
    Deno.test({
      name: `${factory.name}: ${groups[0]}: ${behavior}`,
      ignore: groups.some((group) => !factory.serves.has(group)) || factory.skip?.has(behavior) === true,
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

  function deliveryTest(
    behavior: string,
    run: (fixture: HostUnderTest, deliveries: NonNullable<HostUnderTest["deliveries"]>) => Promise<void>,
  ): void {
    test("effects", behavior, async (fixture, t) => {
      if (!fixture.deliveries) {
        await t.step({ name: "requires a delivery observer", ignore: true, fn() {} });
        return;
      }
      await run(fixture, fixture.deliveries.bind(fixture));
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

      const proposal = await waitForEntry(host, request, "proposal");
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

  test("effects", "undeclared and unavailable tools are refused before a gate opens", async ({ host }) => {
    const missing = { ...tool, name: "unregistered-tool" };
    const epoch = await createClaim(host, journal, { [missing.name]: {} });
    await refusedEffect(host, gatedRequest(epoch, requestKey("undeclared")));
    await refusedEffect(host, { ...gatedRequest(epoch, requestKey("unavailable")), tool: missing });
  });

  for (const cap of ["max", "perScope"] as const) {
    deliveryTest(`${cap} refuses the next proposal in the capped ${cap === "max" ? "bead" : "scope"}`, async (
      { host },
      deliveries,
    ) => {
      const epoch = await createClaim(host, journal, { [tool.name]: { [cap]: 1 } });
      const first = await sendEffect(host, effectRequest(epoch, requestKey("first")));
      await refusedEffect(host, gatedRequest(epoch, requestKey("second")));

      if (cap === "perScope") {
        const elsewhere = requestKey("first", journal, { ...key[1], id: "a%2Fb" });
        const second = await sendEffect(host, effectRequest(epoch, elsewhere));
        assertEquals(await deliveries(), [first, second]);
      } else {
        assertEquals(await deliveries(), [first]);
      }
    });
  }

  deliveryTest("perSubject refuses across beads with the same subject", async (fixture, deliveries) => {
    const { host } = fixture;
    const other = await fixture.open();
    const effects = { [tool.name]: { perSubject: { max: 1, windowMs: 60_000 } } };
    const epoch = await createClaim(host, journal, effects, "shared");
    const same = await createClaim(other, "same-subject", effects, "shared");
    const different = await createClaim(other, "different-subject", effects, "separate");

    const first = await sendEffect(host, effectRequest(epoch));
    await refusedEffect(other, gatedRequest(same, requestKey("send", "same-subject")));
    const second = await sendEffect(other, effectRequest(different, requestKey("send", "different-subject")));
    assertEquals(await deliveries(), [first, second]);
  });

  deliveryTest("an allowed effect records one done outcome and a replay never sends again", async (
    fixture,
    deliveries,
  ) => {
    const { host } = fixture;
    const other = await fixture.open();
    const epoch = await createClaim(host, journal, toolEffects);
    const request = effectRequest(epoch);
    const { operationId } = acceptedProposal(await host.propose(request));
    const { entry } = await waitForOutcome(host, request, "done");
    const delivery = { operationId, input: request.input };
    assertEquals(await deliveries(), [delivery]);

    const replay = await other.propose(request);
    assertEquals(replay, { status: "existing", stage: "done", operationId: delivery.operationId });
    assertEquals((await other.fold({ journal, after: entry.seq, waitMs: quietMs })).entries, []);
    assertEquals((await other.fold({ journal })).entries.filter(({ kind }) => kind === "outcome"), [entry]);
    assertEquals(await deliveries(), [delivery]);
  });

  for (const status of ["done", "declined"] as const) {
    deliveryTest(`effect approval waits for an answer and applies ${status} only once`, async (
      fixture,
      deliveries,
    ) => {
      const { host } = fixture;
      const operator = await fixture.open();
      const epoch = await createClaim(host, journal, toolEffects);
      const request = gatedRequest(epoch);
      const { gateId, operationId } = effectGate(await host.propose(request));
      const proposal = await waitForEntry(host, request, "proposal");
      assertEquals((await host.fold({ journal, after: proposal.seq, waitMs: quietMs })).entries, []);
      assertEquals(await deliveries(), []);

      await operator.answer({ gateId, status, by: "operator" });
      const { entry } = await waitForOutcome(host, request, status, proposal.seq);
      const expected = status === "done" ? [{ operationId, input: request.input }] : [];
      assertEquals(await deliveries(), expected);
      const ledger = await operator.ledger(journal);
      await assertRejects(
        () => operator.answer({ gateId, status: status === "done" ? "declined" : "done", by: "operator" }),
        HostError,
      );
      assertEquals((await host.fold({ journal, after: entry.seq, waitMs: quietMs })).entries, []);
      assertEquals((await host.fold({ journal })).entries, [proposal, entry]);
      assertEquals(await operator.ledger(journal), ledger);
      assertEquals(await deliveries(), expected);
    });
  }

  for (const answerWhileHeld of [false, true]) {
    deliveryTest(
      answerWhileHeld
        ? "a gate answered while held sends on release"
        : "releasing a hold restores a pending gate",
      async ({ host }, deliveries) => {
        const epoch = await createClaim(host, journal, toolEffects);
        const request = gatedRequest(epoch);
        const { gateId, operationId } = effectGate(await host.propose(request));
        const proposal = await waitForEntry(host, request, "proposal");
        const hold = { journal, epoch, key };
        const answer = { gateId, status: "done" as const, by: "operator" };

        assertEquals(await host.hold({ ...hold, held: true }), { stage: "held" });
        if (answerWhileHeld) await host.answer(answer);
        assertEquals((await host.fold({ journal, after: proposal.seq, waitMs: quietMs })).entries, []);
        assertEquals(await deliveries(), []);

        const release = await host.hold({ ...hold, held: false });
        if (!answerWhileHeld) {
          assertEquals(release.stage, "gated");
          assertEquals((await host.fold({ journal, after: proposal.seq, waitMs: quietMs })).entries, []);
          assertEquals(await deliveries(), []);
          await host.answer(answer);
        }
        const { entry } = await waitForOutcome(host, request, "done", proposal.seq);
        assertEquals((await host.fold({ journal, after: entry.seq, waitMs: quietMs })).entries, []);
        assertEquals(await deliveries(), [{ operationId, input: request.input }]);
      },
    );
  }

  test(
    ["effects", "asks"],
    "approvedBy binds a done ask to the tool, binding, and input",
    async ({ host }) => {
      const epoch = await createClaim(host, journal, { ...toolEffects, [otherTool.name]: {} });
      const original = effectRequest(epoch);
      const ask: AskRequest = {
        journal,
        epoch,
        key: requestKey("approval"),
        question: "Approve this effect?",
        about: { tool, input: original.input },
      };
      const gate = await host.ask(ask);
      assertEquals(gate.status, "new");
      await host.answer({ gateId: gate.gateId, status: "done", by: "operator" });
      const { payload } = await waitForOutcome(host, ask, "done");
      const approved = { ...original, approvedBy: payload.outcomeId };
      const result = acceptedProposal(await host.propose(approved));
      assertEquals([result.stage, result.gateId], ["intent", undefined]);
      await waitForOutcome(host, approved, "done");

      // Establish that the other tool can also reach intent, independent of the mismatched approval.
      await sendEffect(host, {
        ...effectRequest(epoch, requestKey("other-tool-control")),
        tool: otherTool,
      });
      for (
        const changed of [
          { ...approved, key: requestKey("changed-tool"), tool: otherTool },
          { ...approved, key: requestKey("changed-binding"), tool: { ...tool, binding: { sink: "other" } } },
          { ...approved, key: requestKey("changed-input"), input: { value: [false, 2] } },
        ]
      ) {
        await refusedEffect(host, changed);
      }
    },
  );

  test("effects", "reclaim fences stale proposals and holds, including proposal replays", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    await host.createBead({ journal, effects: toolEffects });
    const ttlMs = 100;
    const { epoch, leaseUntil } = await held(host, "first", ttlMs);
    const request = gatedRequest(epoch);
    effectGate(await host.propose(request));
    const proposal = await waitForEntry(host, request, "proposal");
    const before = await host.ledger(journal);

    await expire(fixture, leaseUntil, ttlMs);
    await held(other, "second", 10_000);
    await rejects(() => host.propose(request), "stale-epoch");
    await rejects(() => host.propose(effectRequest(epoch, requestKey("stale"))), "stale-epoch");
    await rejects(() => host.hold({ journal, epoch, key, held: true }), "stale-epoch");
    assertEquals((await other.fold({ journal, after: proposal.seq, waitMs: quietMs })).entries, []);
    assertEquals(await other.ledger(journal), before);
  });

  test("effects", "a closed journal refuses a new proposal", async ({ host }) => {
    const epoch = await createClaim(host, journal, toolEffects);
    await host.close({ journal, epoch, status: "done", result: null });
    await assertRejects(() => host.propose(effectRequest(epoch)), HostError);
    assertEquals((await host.fold({ journal, after: 0, waitMs: quietMs })).entries, []);
    assertEquals(await host.ledger(journal), []);
  });

  test("effects", "ledger lists each request once with its identity and final stage", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    const epoch = await createClaim(host, journal, toolEffects);
    const sent = effectRequest(epoch, requestKey("sent"));
    const refused = {
      ...effectRequest(epoch, requestKey("refused")),
      tool: { ...tool, name: "undeclared-tool" },
      input: { value: 2 },
    };
    const delivery = await sendEffect(host, sent);
    const denial = await refusedEffect(host, refused);
    assertEquals((await other.propose(sent)).status, "existing");
    assert(delivery.operationId !== denial.operationId);

    const ledger = await other.ledger(journal);
    assertEquals(ledger.length, 2);
    for (
      const { request, operationId, stage } of [
        { request: sent, operationId: delivery.operationId, stage: "done" },
        { request: refused, operationId: denial.operationId, stage: "refused" },
      ]
    ) {
      const proposal = await waitForEntry(host, request, "proposal");
      const { inputHash } = proposal.payload as unknown as ProposalPayload;
      assert(typeof inputHash === "string" && inputHash.length > 0);
      assertEquals(ledger.find((row) => equal(row.key, request.key)), {
        journal,
        key: request.key,
        tool: request.tool,
        inputHash,
        operationId,
        stage,
      });
    }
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

    const entry = await waitForEntry(host, request, "ask");
    assertEntry(entry, {
      journal,
      epoch,
      key,
      kind: "ask",
      payload: { gateId: first.gateId, question: request.question },
    });
    assertEquals((await host.fold({ journal })).entries, [entry]);
  });

  test("asks", "the first answer wins and unknown gates return not-found", async (fixture) => {
    const { host } = fixture;
    const operator = await fixture.open();
    const epoch = await createClaim(host);
    const request = { journal, epoch, key, question: "Proceed?" };
    const gate = await host.ask(request);
    assert(gate.status === "new");
    const ask = await waitForEntry(host, request, "ask");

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
    const { entry, payload } = await waitForOutcome(host, request, "done", ask.seq);
    assertEntry(entry, {
      journal,
      epoch,
      key,
      kind: "outcome",
      payload: { status: "done", outcomeId: payload.outcomeId, value: { approved: true }, by: "operator" },
    });
    assertEquals((await host.fold({ journal, after: entry.seq, waitMs: quietMs })).entries, []);
    assertEquals((await host.fold({ journal })).entries, [ask, entry]);
  });

  test("asks", "only the named recipient can answer and the outcome records their value and identity", async (
    fixture,
  ) => {
    const { host } = fixture;
    const operator = await fixture.open();
    const epoch = await createClaim(host);
    const request = { journal, epoch, key, question: "Proceed?", to: "recipient" };
    const gate = await host.ask(request);
    assertEquals(gate.status, "new");
    assertId(gate.gateId);
    const ask = await waitForEntry(host, request, "ask");
    const askPayload = {
      gateId: gate.gateId,
      question: request.question,
      to: request.to,
    } satisfies AskPayload;
    assertEquals(ask.payload, askPayload);

    await assertRejects(
      () => operator.answer({ gateId: gate.gateId, status: "done", value: true, by: "someone-else" }),
      HostError,
    );
    assertEquals((await host.fold({ journal, after: ask.seq, waitMs: quietMs })).entries, []);
    await operator.answer({ gateId: gate.gateId, status: "done", value: false, by: request.to });
    const { entry, payload } = await waitForOutcome(host, request, "done", ask.seq);
    assertEquals([payload.value, payload.by], [false, request.to]);
    assertEquals((await host.fold({ journal, after: entry.seq, waitMs: quietMs })).entries, []);
    assertEquals((await host.fold({ journal })).entries, [ask, entry]);
  });

  test("asks", "a timeout records one outcome and refuses a late answer", async (fixture, t) => {
    const { host } = fixture;
    if (!fixture.setNow) {
      await t.step({ name: "requires an injected clock", ignore: true, fn() {} });
      return;
    }
    fixture.setNow(1_000);
    const epoch = await createClaim(host);
    const request = { journal, epoch, key, question: "Proceed?", timeoutMs: 100 };
    const gate = await host.ask(request);
    assertEquals(gate.status, "new");
    assertId(gate.gateId);
    const ask = await waitForEntry(host, request, "ask");
    fixture.setNow(1_099);
    assertEquals((await host.fold({ journal, after: ask.seq, waitMs: quietMs })).entries, []);

    fixture.setNow(1_101);
    const { entry } = await waitForOutcome(host, request, "timeout", ask.seq);
    await assertRejects(
      () => host.answer({ gateId: gate.gateId, status: "done", by: "operator" }),
      HostError,
    );
    assertEquals((await host.fold({ journal, after: entry.seq, waitMs: quietMs })).entries, []);
    assertEquals((await host.fold({ journal })).entries, [ask, entry]);
  });

  test("asks", "changing only about input conflicts under the same key", async ({ host }) => {
    const epoch = await createClaim(host);
    const request: AskRequest = { journal, epoch, key, question: "Proceed?", about: { tool, input: 1 } };
    const gate = await host.ask(request);
    assertEquals(gate.status, "new");
    assertId(gate.gateId);
    const ask = await waitForEntry(host, request, "ask");

    assertEquals(await host.ask({ ...request, about: { tool, input: 2 } }), {
      status: "conflict",
      gateId: gate.gateId,
    });
    assertEquals(await host.ask(request), { status: "existing", gateId: gate.gateId });
    assertEquals((await host.fold({ journal, after: ask.seq, waitMs: quietMs })).entries, []);
  });

  test("asks", "reclaim fences stale asks, including replays", async (fixture) => {
    const { host } = fixture;
    const other = await fixture.open();
    await host.createBead({ journal, effects: {} });
    const ttlMs = 100;
    const { epoch, leaseUntil } = await held(host, "first", ttlMs);
    const request = { journal, epoch, key, question: "Proceed?" };
    const gate = await host.ask(request);
    assertEquals(gate.status, "new");
    const ask = await waitForEntry(host, request, "ask");

    await expire(fixture, leaseUntil, ttlMs);
    const current = await held(other, "second", 10_000);
    await rejects(() => host.ask(request), "stale-epoch");
    await rejects(() => host.ask({ ...request, key: requestKey("stale") }), "stale-epoch");
    assertEquals(await other.ask({ ...request, epoch: current.epoch }), {
      status: "existing",
      gateId: gate.gateId,
    });
    assertEquals((await other.fold({ journal, after: ask.seq, waitMs: quietMs })).entries, []);
  });
}
