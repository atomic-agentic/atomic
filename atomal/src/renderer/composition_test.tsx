// The renderer's parts together: a scope, a sequence, a read, agent state, a request and a delivery
// callback in one small agent, against the fake host, and the same tree recovered from its journal.
//
// The agent loads a number in its first step, keeps it in agent state through the step's `onDone`,
// sends it through an effect in its second step, and settles the journal once the work scope
// reports. Recovery folds the journal into a new root and renders once: nothing is read, delivered
// or proposed again, and the first render already shows the recovered state.

import { assert, assertEquals } from "@std/assert";
import type { ReactNode } from "react";
import type { JournalEntry, Json, ToolRef } from "../host.ts";
import { encodeKey } from "../keys.ts";
import { Sequence } from "./containers.tsx";
import { createDeliverer } from "./delivery.ts";
import { Effect, Result } from "./elements.tsx";
import { sleep, step } from "./reads.ts";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { Scope } from "./scope.tsx";
import { useAgentState } from "./state.ts";
import { ReadsHost } from "./testing/reads_host.ts";

const journal = "compose";
const sink: ToolRef = { name: "sink", binding: { channel: "compose" } };
const options = { deliver: createDeliverer };

const tick = (ms = 5) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function waitFor(ready: () => boolean, what: string): Promise<void> {
  const deadline = performance.now() + 3_000;
  while (!ready()) {
    assert(performance.now() < deadline, `timed out waiting for ${what}`);
    await tick();
  }
}

/** Counts of what the agent's code did, across every root in one test. */
interface Counts {
  loads: number;
  fetchRenders: number;
  loadedDeliveries: number;
  doneDeliveries: number;
  /** The `loaded` value the agent saw on each render, in order. */
  seen: (number | null)[];
}

function newCounts(): Counts {
  return { loads: 0, fetchRenders: 0, loadedDeliveries: 0, doneDeliveries: 0, seen: [] };
}

function Fetch({ counts }: { counts: Counts; onDone?: (output: Json) => void }): ReactNode {
  counts.fetchRenders++;
  const n = step("load", () => {
    counts.loads++;
    return Promise.resolve(41);
  });
  return <Result value={n + 1} />;
}

function Send({ value, pause }: { value: number | null; pause?: number }): ReactNode {
  if (pause !== undefined) sleep("pause", pause);
  if (value === null) return null; // The step's delivery has not landed yet.
  return (
    <>
      <Effect name="send" tool={sink} input={{ value }} />
      <Result value="sent" />
    </>
  );
}

function Agent({ counts, pause }: { counts: Counts; pause?: number }): ReactNode {
  const [loaded, setLoaded] = useAgentState<number | null>("loaded", null);
  const [done, setDone] = useAgentState<boolean>("done", false);
  counts.seen.push(loaded);
  return (
    <>
      <Scope
        name="work"
        onDone={() => {
          counts.doneDeliveries++;
          setDone(true);
        }}
      >
        <Sequence>
          <Fetch
            key="fetch"
            counts={counts}
            onDone={(output) => {
              counts.loadedDeliveries++;
              setLoaded(output as number);
            }}
          />
          <Send key="send" value={loaded} pause={pause} />
        </Sequence>
      </Scope>
      {done && <Result value={{ loaded }} />}
    </>
  );
}

function rootSettlement(host: ReadsHost): JournalEntry | undefined {
  return host.journalEntries(journal).find((e) =>
    e.kind === "settle" && encodeKey(e.key) === `${journal}/$settle`
  );
}

/** Each entry as "kind key", in seq order. */
function shape(host: ReadsHost): string[] {
  return host.journalEntries(journal).map((e) => `${e.kind} ${encodeKey(e.key)}`);
}

async function close(host: ReadsHost, ...roots: AtomalRoot[]): Promise<void> {
  for (const root of roots) root.unmount();
  await Promise.all(roots.map((root) => root.idle()));
  host.shutdown();
}

Deno.test("scope, sequence, read, agent state, request and delivery compose, and recover in one render", async () => {
  const host = new ReadsHost();
  const counts = newCounts();
  const live = createRoot(host, journal, 1, options);
  let recovered: AtomalRoot | undefined;
  try {
    live.render(<Agent counts={counts} />);
    await waitFor(() => rootSettlement(host) !== undefined, "the journal to settle");
    await live.idle();
    await tick(30);

    assertEquals(live.issues, []);
    assertEquals(rootSettlement(host)!.payload, { status: "done", output: { loaded: 42 } });
    assertEquals(counts.loads, 1);
    assertEquals(counts.loadedDeliveries, 1);
    assertEquals(counts.doneDeliveries, 1);
    assertEquals(host.requests("propose").map((r) => r.input), [{ value: 42 }]);
    assertEquals(shape(host), [
      `read ${journal}/work/fetch/load`,
      `settle ${journal}/work/fetch/$settle`,
      `delivery ${journal}/work/fetch/$settle`,
      `proposal ${journal}/work/send/send`,
      `settle ${journal}/work/send/$settle`,
      `settle ${journal}/work/$settle`,
      `delivery ${journal}/work/$settle`,
      `settle ${journal}/$settle`,
    ]);

    // A crash: the process that held the tree is gone. Its requests are held on the way out.
    live.unmount();
    await live.idle();
    const before = host.journalEntries(journal).length;
    const appends = host.requests("append").length;
    const proposals = host.requests("propose").length;
    const fetchRenders = counts.fetchRenders;
    counts.seen.length = 0;

    // Recovery: fold, then one render.
    recovered = await openRoot(host, journal, 1, options);
    recovered.render(<Agent counts={counts} />);
    await recovered.idle();
    await tick(50);
    await recovered.idle();

    assertEquals(counts.seen[0], 42, "the first render after the fold already has the recovered state");
    assertEquals(counts.loads, 1, "the step is not read again");
    assertEquals(counts.fetchRenders, fetchRenders, "a settled scope's content is not rendered again");
    assertEquals(counts.loadedDeliveries, 1, "the step's onDone is not delivered again");
    assertEquals(counts.doneDeliveries, 1, "the scope's onDone is not delivered again");
    // Known gap: a mounted `<Result>` appends its settlement on every mount, recovery included. The
    // host answers with the entry it already holds, so the journal does not change, but it is a
    // write on a path that should make none. Once `<Result>` checks the store first, this is zero.
    assertEquals(
      host.requests("append").slice(appends).map((r) =>
        r.entries.map((e) => `${e.kind} ${encodeKey(e.key)}`)
      ),
      [[`settle ${journal}/$settle`]],
      "recovery repeats only the root's settlement",
    );
    assertEquals(host.journalEntries(journal).length, before, "recovery adds no entry");
    assertEquals(
      host.requests("propose").length,
      proposals,
      "a settled scope's effect stays hidden and is not proposed again",
    );
    assertEquals(recovered.issues, []);
  } finally {
    await close(host, live, ...(recovered ? [recovered] : []));
  }
});

Deno.test("a tree cut off inside the sequence resumes from the journal without repeating finished work", async () => {
  const host = new ReadsHost();
  const counts = newCounts();
  const live = createRoot(host, journal, 1, options);
  let recovered: AtomalRoot | undefined;
  const pauseKey = [{ name: journal }, { name: "work" }, { name: "send" }, { name: "pause" }];
  try {
    live.render(<Agent counts={counts} pause={60_000} />);
    // The first step finished and its result was delivered into agent state; the second waits on a
    // durable timer that has not fired.
    await waitFor(() => host.requests("setTimer").length > 0, "the second step to arm its timer");
    await waitFor(
      () => host.journalEntries(journal).some((e) => e.kind === "delivery"),
      "the first step's delivery",
    );
    await live.idle();
    live.unmount();
    await live.idle();
    assertEquals(host.requests("propose").length, 0, "nothing was sent before the crash");
    assertEquals(rootSettlement(host), undefined);

    // While no process holds the tree, the timer fires and the host records it.
    host.fire(pauseKey);
    counts.seen.length = 0;

    recovered = await openRoot(host, journal, 1, options);
    recovered.render(<Agent counts={counts} pause={60_000} />);
    await waitFor(() => rootSettlement(host) !== undefined, "the recovered tree to settle");
    await recovered.idle();
    await tick(30);

    assertEquals(counts.seen[0], 42, "the recovered state is there on the first render");
    assertEquals(counts.loads, 1, "the finished step is not read again");
    assertEquals(counts.loadedDeliveries, 1, "its onDone is not delivered again");
    assertEquals(counts.doneDeliveries, 1);
    assertEquals(host.requests("propose").map((r) => r.input), [{ value: 42 }]);
    assertEquals(rootSettlement(host)!.payload, { status: "done", output: { loaded: 42 } });
    assertEquals(
      host.journalEntries(journal).filter((e) => e.kind === "delivery").length,
      2,
      "one delivery per answered settlement",
    );
    assertEquals(recovered.issues, []);
  } finally {
    await close(host, live, ...(recovered ? [recovered] : []));
  }
});
