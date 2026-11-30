// The store and the root's runtime plumbing that the renderer's features are built on.

import { assert, assertEquals } from "@std/assert";
import type { ReactNode } from "react";
import { JournalStore } from "./journal_store.ts";
import { openRoot } from "./root.ts";
import { currentRuntime, currentScope, journalVersion, ScopePath, settleKey } from "./runtime.ts";
import { FakeHost } from "./testing/fake_host.ts";

const tick = (ms = 0) => new Promise<void>((resolve) => setTimeout(resolve, ms));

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
