// The store and the root's runtime plumbing that the renderer's features are built on.

import { assert, assertEquals, assertRejects } from "@std/assert";
import type { ReactNode } from "react";
import type { DeliveryPayload, FoldRequest, Json, SnapshotRequest } from "../host.ts";
import { JournalStore, SNAPSHOT_FORMAT, snapshotState } from "./journal_store.ts";
import { openRoot } from "./root.ts";
import { currentRuntime, currentScope, journalVersion, ScopePath, settleKey, stateKey } from "./runtime.ts";
import { stateValue } from "./state.ts";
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
    state: snapshotState(writer, read.seq) as unknown as Json,
  });
  const root = await openRoot(host, "j", 1);
  assertEquals(root.store.first(key, "read"), read);
  assertEquals(root.store.head, read.seq);
});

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
  const snapshot = snapshotState(full, upTo);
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
  host.saveSnapshot({ upTo: 0, state: snapshotState(writer, read.seq) as unknown as Json });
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
