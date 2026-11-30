// The store and the root's runtime plumbing that the renderer's features are built on.

import { assert, assertEquals, assertRejects } from "@std/assert";
import { type ReactNode, useLayoutEffect } from "react";
import {
  type DeliveryPayload,
  type FoldRequest,
  HostError,
  type Json,
  type SnapshotRequest,
} from "../host.ts";
import { createClaimedJournal, withHost } from "../refhost/testing/fixture.ts";
import { createDeliverer } from "./delivery.ts";
import { Result } from "./elements.tsx";
import { JournalStore, SNAPSHOT_FORMAT } from "./journal_store.ts";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { currentRuntime, currentScope, journalVersion, ScopePath, settleKey, stateKey } from "./runtime.ts";
import { Scope } from "./scope.tsx";
import { stateValue, useAgentState } from "./state.ts";
import { FakeHost } from "./testing/fake_host.ts";

const tick = (ms = 0) => new Promise<void>((resolve) => setTimeout(resolve, ms));

class SnapshotHost extends FakeHost {
  #saved?: Pick<SnapshotRequest, "upTo" | "state">;

  saveSnapshot({ upTo, state }: Pick<SnapshotRequest, "upTo" | "state">): void {
    this.#saved = { upTo, state: structuredClone(state) };
  }

  override async fold(req: FoldRequest) {
    const snapshot = req.after === undefined ? this.#saved : undefined;
    if (!snapshot) return super.fold(req);
    const suffix = await super.fold({ ...req, after: snapshot.upTo });
    return { ...suffix, snapshot };
  }
}

Deno.test("openRoot replays a read at the snapshot boundary with no suffix", async () => {
  const host = new SnapshotHost();
  const writer = new JournalStore(host, "j", 1);
  const key = [{ name: "j" }, { name: "scan" }];
  const [read] = await writer.append([{ key, kind: "read", payload: { value: 1 } }]);
  host.saveSnapshot({
    upTo: read.seq,
    state: await writer.snapshotState(read.seq) as unknown as Json,
  });
  const root = await openRoot(host, "j", 1);
  assertEquals(root.store.first(key, "read"), read);
  assertEquals(root.store.head, read.seq);
});

Deno.test("a snapshot keeps a host signal that preceded the renderer's latest append reply", () =>
  withHost(async (host) => {
    const journal = "snapshot-signal";
    const channel = "inbox";
    const epoch = await createClaimedJournal(host, journal);
    const signalKey = [{ name: journal }, { name: channel }];
    const writer = new JournalStore(host, journal, epoch);
    await writer.load();
    await host.readSignals({ journal, epoch, key: signalKey, channel });
    await host.post({ channel, from: "operator", message: "reload" });
    await host.tick();
    const [read] = await writer.append([{
      key: [{ name: journal }, { name: "read" }],
      kind: "read",
      payload: { value: 42 },
    }]);
    assertEquals(writer.all(), [read]);
    const full = (await host.fold({ journal, after: 0 })).entries;
    assertEquals(full.map(({ kind }) => kind), ["signal", "read"]);

    const state = await writer.snapshotState(read.seq);
    await host.snapshot({ journal, epoch, upTo: read.seq, state: state as unknown as Json });
    const root = await openRoot(host, journal, epoch);
    assertEquals(root.store.all(), full, "recovery must include the unseen host signal exactly once");
    assertEquals(root.store.first(signalKey, "signal"), full[0]);

    await host.snapshot({
      journal,
      epoch,
      upTo: read.seq,
      state: { format: "atomal.entries/1", entries: [read] } as unknown as Json,
    });
    const legacy = await openRoot(host, journal, epoch);
    assertEquals(legacy.store.all(), full, "legacy snapshots must refold the retained history");
  }, { channels: { inbox: { from: ["operator"] } } }));

Deno.test("snapshot and full folds reconstruct the same journal indexes and agent state", async () => {
  const host = new SnapshotHost();
  const writer = new JournalStore(host, "j", 1);
  const scope = [{ name: "j" }, { name: "agent" }];
  const state = stateKey(scope, "explicit");
  const deliveryState = stateKey(scope, "delivered");
  const prefixState = stateKey(scope, "prefix");
  for (const id of ["prefix", "suffix"]) {
    const key = [...scope, { name: "step", id }];
    const [read] = await writer.append([
      { key, kind: "read", payload: { value: id } },
      { key, kind: "error", payload: { name: "Error", message: id } },
      { key: state, kind: "state", payload: { value: id } },
      {
        key: settleKey([...scope, { name: "child", id }]),
        kind: "settle",
        payload: { status: "done", output: id },
      },
    ]);
    await writer.append([{
      key,
      kind: "delivery",
      answers: read.seq,
      payload: {
        sets: [
          { key: deliveryState, value: id },
          ...(id === "prefix" ? [{ key: prefixState, value: id }, { key: state, value: "overridden" }] : []),
        ],
      } satisfies DeliveryPayload as unknown as Json,
    }]);
  }
  const full = (await openRoot(host, "j", 1)).store;
  const prefix = full.all().slice(0, 5);
  const upTo = prefix[4].seq;
  const snapshot = await full.snapshotState(upTo);
  assertEquals(snapshot.entries, prefix);
  const saved = { upTo, state: snapshot as unknown as Json };
  host.saveSnapshot(saved);
  const restored = (await openRoot(host, "j", 1)).store;

  assertEquals(restored.snapshot, saved);
  assertEquals(restored.head, full.head);
  assertEquals(restored.all(), full.all());
  for (const { key, kind, seq } of full.all()) {
    assertEquals(restored.first(key, kind), full.first(key, kind));
    assertEquals(restored.last(key, kind), full.last(key, kind));
    assertEquals(restored.entries(key), full.entries(key));
    assertEquals(restored.entries(key, kind), full.entries(key, kind));
    assertEquals(restored.within(key.slice(0, -1)), full.within(key.slice(0, -1)));
    assertEquals(restored.within(key.slice(0, -1), kind), full.within(key.slice(0, -1), kind));
    assertEquals(restored.deliveryFor(seq), full.deliveryFor(seq));
  }
  for (
    const [key, value] of [[state, "suffix"], [deliveryState, "suffix"], [prefixState, "prefix"]] as const
  ) {
    assertEquals(stateValue(full, key), { found: true, value });
    assertEquals(stateValue(restored, key), stateValue(full, key));
  }
});

Deno.test("a fresh root restores sibling state from snapshot and suffix after reordering, without redelivery", async () => {
  const journal = "sibling-recovery";
  const host = new SnapshotHost();
  const increments = { a: 7, b: 13 };
  type Sibling = keyof typeof increments;
  const seen: [Sibling, number][] = [];
  const callbacks: Sibling[] = [];
  const errors: unknown[] = [];
  const options = { onUncaughtError: (error: unknown) => errors.push(error) };
  const live = createRoot(host, journal, 1, options);
  let recovered: AtomalRoot | undefined;

  function Counter({ name }: { name: Sibling }) {
    const [count, setCount] = useAgentState<number>("count", 0);
    useLayoutEffect(() => {
      seen.push([name, count]);
    });
    return (
      <Scope
        name="increment"
        onDone={() => {
          callbacks.push(name);
          setCount((previous) => previous + increments[name]);
        }}
      >
        <Result value={null} />
      </Scope>
    );
  }

  function tree(order: Sibling[]) {
    return order.map((name) => (
      <ScopePath key={name} segment={{ name }}>
        <Counter name={name} />
      </ScopePath>
    ));
  }

  async function waitFor(ready: () => boolean, what: string) {
    const deadline = performance.now() + 3_000;
    while (!ready() && errors.length === 0 && performance.now() < deadline) await tick(5);
    assertEquals(errors, []);
    assert(ready(), `timed out waiting for ${what}`);
  }

  try {
    live.render(tree(["a", "b"]));
    await waitFor(() =>
      seen.some(([name, count]) => name === "a" && count === 7) &&
      seen.some(([name, count]) => name === "b" && count === 13), "both callback values");
    assertEquals(callbacks.toSorted(), ["a", "b"]);
    const entries = [...host.journalEntries(journal)];
    const deliveries = entries.filter(({ kind }) => kind === "delivery");
    assertEquals(deliveries.length, 2);
    const upTo = deliveries[0].seq;
    host.saveSnapshot({ upTo, state: await live.store.snapshotState(upTo) as unknown as Json });

    live.unmount();
    await live.idle();
    host.setEpoch(journal, 2);
    const appendCount = host.requests("append").length;
    seen.length = 0;

    const deliveryChecks = new Map<number, Promise<void>>();
    recovered = await openRoot(host, journal, 2, {
      ...options,
      deliver(store) {
        const deliver = createDeliverer(store);
        return (entry, callback) => {
          const result = deliver(entry, callback);
          deliveryChecks.set(entry.seq, result);
          return result;
        };
      },
    });
    recovered.render(tree(["b", "a"]));
    await waitFor(() => deliveryChecks.size === 2, "both historical completions to reach the deliverer");
    await Promise.all(deliveryChecks.values());
    assertEquals(seen.slice(0, 2), [["b", 13], ["a", 7]], "the first commit restores state by scope");
    assertEquals(callbacks.toSorted(), ["a", "b"], "recorded callbacks do not run during recovery");
    assertEquals(host.requests("append").length, appendCount);
    assertEquals(host.journalEntries(journal), entries);
    assertEquals(errors, []);
  } finally {
    live.unmount();
    recovered?.unmount();
    await Promise.all([live.idle(), recovered?.idle()]);
    host.shutdown();
  }
});

Deno.test("load refuses a foreign snapshot format", async () => {
  const host = new SnapshotHost();
  const invalidStates: Json[] = [
    null,
    1,
    [],
    { format: "foreign", entries: [] },
    { format: SNAPSHOT_FORMAT },
  ];
  for (const state of invalidStates) {
    host.saveSnapshot({ upTo: 0, state });
    await assertRejects(
      () => openRoot(host, "j", 1),
      Error,
      `Invalid renderer snapshot: expected ${SNAPSHOT_FORMAT} with entries`,
    );
  }
});

Deno.test("load refuses malformed entries even with the renderer snapshot format", async () => {
  const host = new SnapshotHost();
  const entry = {
    seq: 1,
    journal: "j",
    epoch: 1,
    kind: "state",
    key: [{ name: "j" }],
    payload: { value: 1 },
  };
  const { payload: _payload, ...withoutPayload } = entry;
  const invalidEntries: [Json, string][] = [
    [null, "entry has no valid sequence"],
    [0, "entry has no valid sequence"],
    [{ ...entry, seq: 0 }, "entry has no valid sequence"],
    [{ ...entry, seq: 0.5 }, "entry has no valid sequence"],
    [{ ...entry, journal: "other" }, "invalid journal entry at seq 1"],
    [{ ...entry, kind: "unknown" }, "invalid journal entry at seq 1"],
    [{ ...entry, kind: ["state"] }, "invalid journal entry at seq 1"],
    [{ ...entry, epoch: -1 }, "invalid journal entry at seq 1"],
    [{ ...entry, epoch: 0.5 }, "invalid journal entry at seq 1"],
    [withoutPayload, "invalid journal entry at seq 1"],
    [{ ...entry, kind: "delivery" }, "invalid journal entry at seq 1"],
    [{ ...entry, kind: "delivery", answers: 0.5 }, "invalid journal entry at seq 1"],
    [{ ...entry, kind: "delivery", answers: 0 }, "invalid journal entry at seq 1"],
    [{ ...entry, answers: 1 }, "invalid journal entry at seq 1"],
    [{ ...entry, key: [] }, "invalid key at seq 1"],
    [{ ...entry, key: [{ name: "other" }] }, "key at seq 1 is outside journal j"],
  ];
  for (const [invalid, reason] of invalidEntries) {
    host.saveSnapshot({ upTo: 1, state: { format: SNAPSHOT_FORMAT, entries: [invalid] } });
    await assertRejects(() => openRoot(host, "j", 1), Error, `Invalid renderer snapshot: ${reason}`);
  }
});

Deno.test("load refuses snapshot entries past upTo", async () => {
  const host = new SnapshotHost();
  const writer = new JournalStore(host, "j", 1);
  const [read] = await writer.append([{ key: [{ name: "j" }], kind: "read", payload: { value: 1 } }]);
  host.saveSnapshot({ upTo: 0, state: await writer.snapshotState(read.seq) as unknown as Json });
  await assertRejects(
    () => openRoot(host, "j", 1),
    Error,
    `Invalid renderer snapshot: entry seq ${read.seq} exceeds upTo 0`,
  );
});

Deno.test("load refuses an invalid snapshot cursor", async () => {
  const host = new SnapshotHost();
  for (const upTo of [-1, 0.5]) {
    host.saveSnapshot({ upTo, state: { format: SNAPSHOT_FORMAT, entries: [] } });
    await assertRejects(
      () => openRoot(host, "j", 1),
      Error,
      `Invalid renderer snapshot: invalid upTo ${upTo}`,
    );
  }
});

Deno.test("an append that repeats a one-per-key entry gets the first one back, and the store keeps one copy", async () => {
  const host = new FakeHost();
  const store = new JournalStore(host, "j", 1);
  const key = [{ name: "j" }, { name: "scan" }];
  const [first] = await store.append([{ key, kind: "read", payload: { value: 1 } }]);
  const [again] = await store.append([{ key, kind: "read", payload: { value: 2 } }]);
  assertEquals(again.seq, first.seq);
  assertEquals(again.payload, { value: 1 });
  assertEquals(store.entries(key, "read").length, 1);
  assertEquals(store.within([{ name: "j" }]).length, 1);
});

Deno.test("load folds what is recorded, and watch picks up host-written entries, including one with a lower seq than an append", async () => {
  const host = new FakeHost();
  const scope = [{ name: "j" }, { name: "a" }];
  host.hostAppend("j", { key: [...scope, { name: "t" }], kind: "timer", payload: { fireAt: 1 } });
  const store = new JournalStore(host, "j", 1);
  await store.load();
  assertEquals(store.head, 1);

  const waited = store.waitFor([...scope, { name: "late" }], "outcome");
  const stop = store.watch(50);
  host.hostAppend("j", {
    key: [...scope, { name: "late" }],
    kind: "outcome",
    payload: { status: "done", outcomeId: "o1" },
  });
  const entry = await waited;
  assertEquals(entry.kind, "outcome");
  await store.append([{ key: settleKey(scope), kind: "settle", payload: { status: "done", output: null } }]);
  stop();
  host.shutdown();
  await tick(10);
  assertEquals(store.all().map((e) => e.kind), ["timer", "outcome", "settle"]);
  assertEquals(store.errors, []);
});

Deno.test("a root provides its runtime and scope, and readers re-render when the store moves", async () => {
  const host = new FakeHost();
  const root = await openRoot(host, "j", 1, { watchMs: 50 });
  const seen: number[] = [];
  function Reader(): ReactNode {
    journalVersion();
    const runtime = currentRuntime();
    const scope = currentScope();
    assertEquals(scope, [{ name: "j" }, { name: "s" }]);
    seen.push(runtime.store.within(scope).length);
    return null;
  }
  root.render(
    <ScopePath segment={{ name: "s" }}>
      <Reader />
    </ScopePath>,
  );
  await tick(30);
  host.hostAppend("j", {
    key: [{ name: "j" }, { name: "s" }, { name: "x" }],
    kind: "signal",
    payload: { channel: "c", messages: [], cursor: 0 },
  });
  await tick(60);
  root.unmount();
  host.shutdown();
  await tick(10);
  assert(seen.includes(0) && seen.includes(1), `renders saw ${JSON.stringify(seen)}`);
});

Deno.test("paged recovery refuses a non-progressing continuation instead of looping", async () => {
  const host = new FakeHost();
  const journal = "j";
  const entry = { journal, epoch: 1, seq: 1, key: [{ name: journal }], kind: "state" as const, payload: 1 };
  let calls = 0;
  host.fold = (request) => {
    calls++;
    if (calls === 2) assertEquals(request, { journal, after: 1, page: { through: 2 } });
    return Promise.resolve({
      journal,
      epoch: 1,
      head: 2,
      entries: calls === 1 ? [entry] : [],
      page: { through: 2, nextAfter: 1 },
    });
  };
  const store = new JournalStore(host, journal, 1);
  const error = await assertRejects(() => store.load(), HostError, "Invalid journal fold page");
  assertEquals(error.code, "protocol");
  assertEquals(calls, 2);
});

Deno.test("paged recovery refuses a terminal frame that omits the pinned head", async () => {
  const host = new FakeHost();
  const journal = "j";
  const entry = { journal, epoch: 1, seq: 1, key: [{ name: journal }], kind: "state" as const, payload: 1 };
  let calls = 0;
  host.fold = (request) => {
    calls++;
    if (calls === 1) {
      return Promise.resolve({
        journal,
        epoch: 1,
        head: 3,
        entries: [entry],
        page: { through: 3, nextAfter: 1 },
      });
    }
    assertEquals(request, { journal, after: 1, page: { through: 3 } });
    return Promise.resolve({
      journal,
      epoch: 1,
      head: 4,
      entries: [],
      page: { through: 3, nextAfter: 3 },
    });
  };
  const store = new JournalStore(host, journal, 1);
  const error = await assertRejects(
    () => store.load(),
    HostError,
    "Journal fold page omitted the recovery boundary",
  );
  assertEquals(error.code, "protocol");
  assertEquals(calls, 2);
});
