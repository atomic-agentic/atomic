import { assert, assertEquals } from "@std/assert";
import { Suspense, useLayoutEffect } from "react";
import { encodeKey } from "../keys.ts";
import { step } from "./reads.ts";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { ScopePath } from "./runtime.ts";
import { FakeHost } from "./testing/fake_host.ts";

Deno.test("conditional and loop reads replay by key after reordering siblings and reopening the root", async () => {
  const journal = "read-keys";
  const host = new FakeHost();
  const computed: string[] = [];
  const committed: number[][] = [];
  const uncaught: unknown[] = [];
  const options = { onUncaughtError: (error: unknown) => uncaught.push(error) };

  function Sibling({ id }: { id: string }) {
    const value = step("sibling", async () => {
      computed.push(`sibling-${id}`);
      return id === "a" ? 10 : 20;
    });
    useLayoutEffect(() => {
      committed.push([value]);
    });
    return null;
  }

  function Reader({ enabled, ids }: { enabled: boolean; ids: string[] }) {
    let conditional = 0;
    if (enabled) {
      conditional = step("conditional", async () => {
        computed.push("conditional");
        return 42;
      });
    }
    const values = ids.map((id) =>
      step("loop", async () => {
        computed.push(`loop-${id}`);
        return id === "a" ? 1 : 2;
      }, { id })
    );
    useLayoutEffect(() => {
      committed.push([conditional, ...values]);
    });
    return ids.map((id) => (
      <ScopePath key={id} segment={{ name: id }}>
        <Sibling id={id} />
      </ScopePath>
    ));
  }

  async function render(root: AtomalRoot, ids: string[], expected: number[][]) {
    committed.length = 0;
    root.render(
      <Suspense fallback={null}>
        <Reader enabled ids={ids} />
      </Suspense>,
    );
    const deadline = performance.now() + 3_000;
    while (committed.length < expected.length && uncaught.length === 0 && performance.now() < deadline) {
      await new Promise<void>((resolve) => setTimeout(resolve, 5));
    }
    assertEquals(uncaught, []);
    assertEquals(committed, expected);
    await root.idle();
  }

  const live = createRoot(host, journal, 1, options);
  let recovered: AtomalRoot | undefined;
  try {
    await render(live, ["a", "b"], [[10], [20], [42, 1, 2]]);
    assertEquals([...computed].sort(), ["conditional", "loop-a", "loop-b", "sibling-a", "sibling-b"]);
    const entries = [...host.journalEntries(journal)];
    const keys = entries.map(({ key }) => encodeKey(key)).sort();
    assertEquals(keys, [
      "read-keys/a/sibling",
      "read-keys/b/sibling",
      "read-keys/conditional",
      "read-keys/loop#a",
      "read-keys/loop#b",
    ]);
    assert(entries.every(({ kind }) => kind === "read"));
    const appends = host.requests("append").length;
    computed.length = 0;

    await render(live, ["b", "a"], [[20], [10], [42, 2, 1]]);
    assertEquals(computed, []);
    assertEquals(host.journalEntries(journal), entries);
    assertEquals(host.requests("append").length, appends);

    live.unmount();
    await live.idle();
    host.setEpoch(journal, 2);
    recovered = await openRoot(host, journal, 2, options);
    await render(recovered, ["b", "a"], [[20], [10], [42, 2, 1]]);
    assertEquals(computed, []);
    assertEquals(host.journalEntries(journal), entries);
    assertEquals(host.requests("append").length, appends);
  } finally {
    live.unmount();
    recovered?.unmount();
    await live.idle();
    await recovered?.idle();
  }
});
