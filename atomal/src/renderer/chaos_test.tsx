import { assert, assertEquals } from "@std/assert";
import { type ReactNode, Suspense, use } from "react";
import type { JournalEntry, Key, ToolRef } from "../host.ts";
import { encodeKey } from "../keys.ts";
import {
  chaosHooks,
  type ChaosOptions,
  ChaosPoint,
  type ChaosRun,
  journalShape,
  runChaos,
} from "./chaos.tsx";
import { Effect } from "./elements.tsx";
import { openRoot } from "./root.ts";
import { currentRuntime, EffectConflict, ScopePath } from "./runtime.ts";
import { FakeHost } from "./testing/fake_host.ts";

const journal = "chaos-bead";
const epoch = 1;
const sink: ToolRef = { name: "sink", binding: { channel: "test" } };
const tick = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
const settleMs = 420; // React can throttle a Suspense reveal by about 300 ms.

function recordRead(host: FakeHost, id: string): Key {
  const key = [{ name: journal }, { name: "read", id }];
  host.hostAppend(journal, { key, kind: "read", payload: { value: `recorded ${id}` } });
  return key;
}

function Reader({ readKey, onSuspend }: { readKey: Key; onSuspend?: (promise: Promise<void>) => void }) {
  const runtime = currentRuntime();
  const entry = runtime.store.first(readKey, "read");
  assert(entry, `expected a recorded value at ${encodeKey(readKey)}`);
  const pending = runtime.chaos.beforeRead?.(readKey);
  if (pending) {
    onSuspend?.(pending);
    use(pending);
  }
  return <Effect name="publish" id={readKey.at(-1)?.id} tool={sink} input={entry.payload} />;
}

function effectsTree(host: FakeHost): ReactNode {
  const readKeys = ["a", "b", "c"].map((id) => recordRead(host, id));
  return (
    <ScopePath segment={{ name: "workflow" }}>
      <Effect name="start" tool={sink} input={{ step: "start" }} />
      <ChaosPoint>
        <ScopePath segment={{ name: "reports", id: "daily" }}>
          <Effect name="index" tool={sink} input={1} />
          <Suspense fallback={null}>
            {readKeys.map((readKey) => <Reader key={encodeKey(readKey)} readKey={readKey} />)}
          </Suspense>
        </ScopePath>
      </ChaosPoint>
    </ScopePath>
  );
}

async function runPlain(host: FakeHost, element: ReactNode): Promise<ChaosRun> {
  const root = await openRoot(host, journal, epoch);
  try {
    root.render(element);
    await tick(60);
    await root.idle();
  } finally {
    root.unmount();
    await root.idle();
  }
  return { entries: [...host.journalEntries(journal)], issues: root.issues, remounts: 0, suspensions: 0 };
}

function proposedKeys(host: FakeHost): string[] {
  return [...new Set(host.requests("propose").map(({ key }) => encodeKey(key)))].sort();
}

async function runEffects(options?: ChaosOptions): Promise<{
  result: ChaosRun;
  keys: string[];
  starts: number;
  indexes: number;
}> {
  const host = new FakeHost();
  try {
    const element = effectsTree(host);
    const result = options
      ? await runChaos({ host, journal, epoch, element, settleMs, ...options })
      : await runPlain(host, element);
    const proposals = host.keys("propose");
    return {
      result,
      keys: proposedKeys(host),
      starts: proposals.filter((key) => key === "workflow/start").length,
      indexes: proposals.filter((key) => key === "workflow/reports#daily/index").length,
    };
  } finally {
    host.shutdown();
  }
}

Deno.test("chaos preserves the journal and effect keys across whole-tree and subtree remounts", async () => {
  const plain = await runEffects();
  assertEquals(plain.result.issues, []);
  assertEquals(plain.keys, [
    `${journal}/workflow/reports#daily/index`,
    `${journal}/workflow/reports#daily/publish#a`,
    `${journal}/workflow/reports#daily/publish#b`,
    `${journal}/workflow/reports#daily/publish#c`,
    `${journal}/workflow/start`,
  ]);
  for (const seed of [1, 23, 42]) {
    const chaos = await runEffects({ seed, remounts: 1, remountEveryMs: 40 });
    assertEquals(chaos.result.issues, [], `seed ${seed}`);
    assertEquals(journalShape(chaos.result.entries), journalShape(plain.result.entries), `seed ${seed}`);
    assertEquals(chaos.keys, plain.keys, `seed ${seed}`);
    assertEquals(chaos.starts, 2, `seed ${seed} remounted the whole tree once`);
    assert(chaos.indexes > chaos.starts, `seed ${seed} independently remounted the marked subtree`);
  }
});

Deno.test("the same seed repeats the remount and suspension decisions", async () => {
  const options = { seed: 42, remounts: 2, remountEveryMs: 40 };
  const first = await runEffects(options);
  const replay = await runEffects(options);
  assertEquals(first.result.issues, []);
  assertEquals(replay.result.issues, []);
  assertEquals(first.starts, 3);
  assertEquals(first.result.suspensions, 1);
  assert(first.result.remounts > options.remounts);
  assertEquals(replay.result.suspensions, first.result.suspensions);
  assertEquals(replay.result.remounts, first.result.remounts);
  assertEquals(replay.starts, first.starts);
  assertEquals(replay.indexes, first.indexes);
});

Deno.test("recorded reads suspend on one shared promise per key and then publish the value", async () => {
  const host = new FakeHost();
  try {
    const key = recordRead(host, "once");
    const promises = new Set<Promise<void>>();
    const result = await runChaos({
      host,
      journal,
      epoch,
      seed: 42,
      suspendRate: 1,
      remounts: 1,
      settleMs,
      element: (
        <Suspense fallback={null}>
          <Reader readKey={key} onSuspend={(pending) => promises.add(pending)} />
        </Suspense>
      ),
    });
    assertEquals(result.issues, []);
    assertEquals(result.suspensions, 1);
    assertEquals(promises.size, 1);
    assertEquals(result.remounts, 1);
    const proposals = host.requests("propose");
    assert(proposals.length > 0, "the reader committed after suspension");
    assertEquals(proposedKeys(host), [`${journal}/publish#once`]);
    for (const { input } of proposals) assertEquals(input, { value: "recorded once" });
  } finally {
    host.shutdown();
  }
});

Deno.test("a pending suspension survives microtasks and is shared by canonical key", async () => {
  const hooks = chaosHooks({ seed: 1, suspendRate: 1 });
  const key = [{ name: journal }, { name: "read", id: "once" }];
  const pending = hooks.beforeRead?.(key);
  assert(pending);
  let resolved = false;
  pending.then(() => resolved = true);
  await Promise.resolve();
  assertEquals(resolved, false);
  assertEquals(hooks.beforeRead?.(structuredClone(key)), pending);
  assertEquals(hooks.suspensions, 1);
  await pending;
  assertEquals(hooks.beforeRead?.(key), undefined);
  assertEquals(hooks.suspensions, 1);
});

let renders = 0;
function ImpureEffect() {
  return <Effect name="impure" tool={sink} input={{ render: ++renders }} />;
}

Deno.test("chaos catches an effect whose input depends on the render count", async () => {
  const plain = new FakeHost();
  const chaos = new FakeHost();
  try {
    renders = 0;
    const baseline = await runPlain(plain, <ImpureEffect />);
    assertEquals(baseline.issues, []);
    assertEquals(plain.requests("propose").map(({ input }) => input), [{ render: 1 }]);
    renders = 0;
    // The host refuses the changed input with a conflict, and the renderer throws it into the nearest
    // boundary as an `EffectConflict`. This tree has no boundary, so the chaos run fails with it.
    let thrown: unknown;
    try {
      await runChaos({ host: chaos, journal, epoch, seed: 1, element: <ImpureEffect />, settleMs: 180 });
    } catch (error) {
      thrown = error;
    }
    assert(thrown instanceof AggregateError, "the chaos run fails");
    assert(
      thrown.errors.some((error) =>
        error instanceof EffectConflict && encodeKey(error.key) === `${journal}/impure`
      ),
      "the same effect key changed its input under chaos",
    );
    assertEquals(proposedKeys(chaos), [`${journal}/impure`]);
    const [firstProposal] = chaos.requests("propose");
    assertEquals(firstProposal.input, { render: 2 }, "StrictMode rendered twice before the first commit");
    assertEquals(journalShape(baseline.entries).length, 1);
  } finally {
    plain.shutdown();
    chaos.shutdown();
  }
});

Deno.test("journal shapes ignore order and generated metadata while preserving payload and duplicates", () => {
  const key = [{ name: journal }, { name: "report#daily", attempt: 0 }];
  const proposal: JournalEntry = {
    journal,
    key,
    seq: 1,
    epoch: 1,
    kind: "proposal",
    payload: { tool: { name: "sink", binding: null }, operationId: "op-1", inputHash: "input" },
  };
  const read: JournalEntry = {
    journal,
    key,
    seq: 2,
    epoch: 1,
    kind: "read",
    payload: { value: { operationId: "application value" } },
  };
  const shape = journalShape([proposal, read, read]);
  assertEquals(shape, [
    `["proposal","${journal}/report%23daily@0",{"inputHash":"input","tool":{"binding":null,"name":"sink"}}]`,
    `["read","${journal}/report%23daily@0",{"value":{"operationId":"application value"}}]`,
    `["read","${journal}/report%23daily@0",{"value":{"operationId":"application value"}}]`,
  ]);
  assertEquals(
    journalShape([
      { ...read, seq: 10, epoch: 2 },
      { ...read, seq: 11, epoch: 2 },
      {
        ...proposal,
        seq: 12,
        epoch: 2,
        payload: { inputHash: "input", operationId: "op-9", tool: { binding: null, name: "sink" } },
      },
    ]),
    shape,
  );
});
