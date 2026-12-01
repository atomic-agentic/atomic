import { assert, assertEquals, assertInstanceOf, assertStrictEquals } from "@std/assert";
import { Component, Suspense, use, useLayoutEffect } from "react";
import { type AppendRequest, type FoldRequest, HostError, type JournalEntry } from "../host.ts";
import { Advance } from "./advance.tsx";
import { createDeliverer } from "./delivery.ts";
import { ErrorBoundary } from "./error_boundary.tsx";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { advanceKey, currentRuntime, settleKey, stateKey, useFailure } from "./runtime.ts";
import { Scope } from "./scope.tsx";
import { useAgentState } from "./state.ts";
import { FakeHost } from "./testing/fake_host.ts";

const journal = "callbacks";
const scope = [{ name: journal }];
const countKey = stateKey(scope, "count");
const options = { deliver: createDeliverer };
type CounterSet = (next: number | ((prev: number) => number)) => void;

const tick = (ms = 30) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function settle(...roots: AtomalRoot[]): Promise<void> {
  await tick();
  await Promise.all(roots.map((root) => root.idle()));
  await tick();
}

function resultEntry(host: FakeHost): JournalEntry {
  return host.hostAppend(journal, {
    key: [...scope, { name: "result" }],
    kind: "outcome",
    payload: { status: "done", outcomeId: "result-1", value: 42 },
  });
}

function DeliveryCounter({ entry, seen, run, submitted }: {
  entry: JournalEntry;
  seen: number[];
  run: (set: CounterSet) => void;
  submitted?: Promise<void>[];
}): null {
  const [count, set] = useAgentState<number>("count", 0);
  const { deliver } = currentRuntime();
  const [fail, rethrow] = useFailure();
  useLayoutEffect(() => {
    seen.push(count);
    const delivery = deliver(entry, () => run(set));
    submitted?.push(delivery);
    delivery.catch(fail);
  });
  rethrow();
  return null;
}

function captureErrors() {
  const original = console.error;
  const seen: unknown[][] = [];
  console.error = (...args: unknown[]) => seen.push(args);
  return { seen, restore: () => console.error = original };
}

Deno.test("useAgentState records values and restores them on the first render after recovery", async () => {
  const host = new FakeHost();
  const first = createRoot(host, journal, 1, options);
  const seen: (number | null)[] = [];
  let write!: (next: number | null | ((prev: number | null) => number | null)) => void;
  function Counter() {
    const [count, set] = useAgentState<number | null>("count", 1);
    useLayoutEffect(() => {
      seen.push(count);
      write = set;
    });
    return null;
  }

  try {
    first.render(<Counter />);
    await settle(first);
    assertEquals(seen, [1]);
    assertEquals(host.journalEntries(journal), []);

    write(4);
    await settle(first);
    assertEquals(seen.at(-1), 4);
    assertEquals(first.store.entries(countKey, "state").map((entry) => entry.payload), [{ value: 4 }]);

    write((previous) => {
      assertEquals(previous, 4);
      return null;
    });
    await settle(first);
    assertEquals(seen.at(-1), null);
    assertEquals(first.store.entries(countKey, "state").map((entry) => entry.payload), [
      { value: 4 },
      { value: null },
    ]);
  } finally {
    first.unmount();
  }

  const root = await openRoot(host, journal, 1, options);
  try {
    seen.length = 0;
    root.render(<Counter />);
    await settle(root);
    assertEquals(seen[0], null);
    assertEquals(host.journalEntries(journal).length, 2);
  } finally {
    root.unmount();
  }
});

Deno.test("StrictMode and re-renders deliver one ordered batch; a later state entry supersedes it", async () => {
  const host = new FakeHost();
  const entry = resultEntry(host);
  const root = await openRoot(host, journal, 1, { ...options, strict: true });
  const seen: number[] = [];
  let calls = 0;
  let write!: CounterSet;
  try {
    root.render(
      <DeliveryCounter
        entry={entry}
        seen={seen}
        run={(set) => {
          calls++;
          write = set;
          set(3);
          set((previous) => previous + 2);
        }}
      />,
    );
    await settle(root);
    assert(seen.filter((value) => value === 0).length >= 2, "StrictMode replayed the layout effect");
    assertEquals(seen.at(-1), 5);

    const delivery = root.store.deliveryFor(entry.seq);
    assert(delivery);
    assertEquals(delivery.key, entry.key);
    assertEquals(delivery.answers, entry.seq);
    assertEquals<unknown>(delivery.payload, {
      sets: [{ key: countKey, value: 3 }, { key: countKey, value: 5 }],
    });
    assertEquals(host.journalEntries(journal).map((item) => item.kind), ["outcome", "delivery"]);
    assertEquals(host.requests("append").length, 1);

    write((previous) => previous + 1);
    await settle(root);
    assertEquals(seen.at(-1), 6);
    assertEquals(calls, 1);
    assertEquals(host.journalEntries(journal).map((item) => item.kind), ["outcome", "delivery", "state"]);
  } finally {
    root.unmount();
  }
});

Deno.test("recovery applies a callback's state once after an interruption before its delivery append", async () => {
  const host = new FakeHost();
  const errors: unknown[] = [];
  const first = createRoot(host, journal, 1, {
    ...options,
    retry: false,
    onUncaughtError: (error) => errors.push(error),
  });
  const entry = resultEntry(host);
  first.store.apply([entry]);
  const interrupted = new HostError("unavailable", "stopped before the delivery append");
  host.failNext("append", interrupted);
  const seen: number[] = [];
  let calls = 0;
  const run = (set: CounterSet) => {
    calls++;
    set((previous) => previous + 1);
  };

  try {
    first.render(<DeliveryCounter entry={entry} seen={seen} run={run} />);
    await settle(first);
    assertEquals(calls, 1);
    assertEquals(seen, [0]);
    assertEquals(errors, [interrupted]);
    assertEquals(host.journalEntries(journal), [entry]);
  } finally {
    first.unmount();
  }

  host.setEpoch(journal, 2);
  const recovered = await openRoot(host, journal, 2, options);
  try {
    seen.length = 0;
    calls = 0;
    recovered.render(<DeliveryCounter entry={entry} seen={seen} run={run} />);
    await settle(recovered);
    assertEquals(calls, 1);
    assertEquals(seen.at(-1), 1);
    assertEquals(host.journalEntries(journal).map((item) => item.kind), ["outcome", "delivery"]);
    const delivery = recovered.store.deliveryFor(entry.seq);
    assert(delivery);
    assertEquals<unknown>(delivery.payload, { sets: [{ key: countKey, value: 1 }] });
  } finally {
    recovered.unmount();
  }

  host.setEpoch(journal, 3);
  const root = await openRoot(host, journal, 3, options);
  try {
    seen.length = 0;
    calls = 0;
    root.render(<DeliveryCounter entry={entry} seen={seen} run={run} />);
    await settle(root);
    assertEquals(calls, 0);
    assertEquals(seen[0], 1);
    assertEquals(host.journalEntries(journal).length, 2);
  } finally {
    root.unmount();
  }
});

for (
  const [code, failures, expectedAttempts] of [
    ["stale-epoch", 1, 1],
    ["unavailable", 5, 5],
    ["unavailable", 2, 3],
  ] as const
) {
  const succeeds = failures < expectedAttempts;
  Deno.test(`scope delivery ${succeeds ? "recovers after retries" : `rejects on ${code} and reaches the root`}`, async () => {
    const host = new FakeHost();
    const source = host.hostAppend(journal, {
      key: settleKey([...scope, { name: "source" }]),
      kind: "settle",
      payload: { status: "done", output: 42 },
    });
    const failure = new HostError(code, "injected delivery append failure");
    for (let i = 0; i < failures; i++) host.failNext("append", failure);
    const submitted = Promise.withResolvers<{ delivery: Promise<void> }>();
    const uncaught: unknown[] = [];
    const callbackErrors: unknown[] = [];
    const outputs: unknown[] = [];
    const root = await openRoot(host, journal, 1, {
      onUncaughtError: (error) => uncaught.push(error),
      deliver(store) {
        const deliver = createDeliverer(store);
        return (entry, callback) => {
          const delivery = deliver(entry, callback);
          submitted.resolve({ delivery });
          return delivery;
        };
      },
    });
    try {
      const onError = (error: unknown) => callbackErrors.push(error);
      root.render(
        <ErrorBoundary id="outer" onError={onError}>
          <ErrorBoundary id="inner" onError={onError}>
            <Scope name="source" onDone={(output) => outputs.push(output)} />
          </ErrorBoundary>
        </ErrorBoundary>,
      );
      await settle(root);
      const result = await Promise.race([submitted.promise, Promise.resolve(undefined)]);
      assert(result, "the scope must call Deliver on commit");
      if (succeeds) {
        await result.delivery;
        const recorded = root.store.deliveryFor(source.seq);
        assert(recorded);
        assertEquals(host.journalEntries(journal), [source, recorded]);
        assertEquals(uncaught, []);
      } else {
        const rejection = await result.delivery.then(() => undefined, (error) => error);
        assertStrictEquals(rejection, failure);
        await settle(root);
        assertEquals(uncaught.length, 1, "the refusal must bypass both journaled boundaries");
        assertStrictEquals(uncaught[0], failure);
        assertEquals(host.journalEntries(journal), [source]);
      }
      assertEquals(outputs, [42], "the retries reuse the callback's staged output");
      assertEquals(callbackErrors, []);
      assertEquals(root.issues, []);
      assertEquals(host.requests("append").length, expectedAttempts);
      assert(host.requests("append").every((req) => req.entries.every((entry) => entry.kind === "delivery")));
    } finally {
      root.unmount();
    }
  });
}

class PausedHost extends FakeHost {
  readonly #pause = Promise.withResolvers<void>();
  attempts = 0;

  constructor(readonly kind: "read" | "delivery" = "delivery") {
    super();
  }

  release() {
    this.#pause.resolve();
  }

  override async append(req: AppendRequest) {
    if (req.entries.some((entry) => entry.kind === this.kind)) {
      this.attempts++;
      await this.#pause.promise;
    }
    return super.append(req);
  }
}

Deno.test("concurrent deliveries preserve both state updates through recovery", async () => {
  const host = new PausedHost();
  const first = resultEntry(host);
  const second = host.hostAppend(journal, {
    key: [...scope, { name: "other" }],
    kind: "outcome",
    payload: { status: "done", outcomeId: "result-2", value: 42 },
  });
  const outcomes = [first, second];
  const root = await openRoot(host, journal, 1, options);
  const submitted = Promise.withResolvers<Promise<void>[]>();
  function Agent() {
    const { deliver } = currentRuntime();
    const [, set] = useAgentState<number>("count", 0);
    useLayoutEffect(() => {
      submitted.resolve(outcomes.map((entry) => deliver(entry, () => set((count) => count + 1))));
    }, []);
    return null;
  }
  try {
    root.render(<Agent />);
    const deliveries = await submitted.promise;
    assertEquals(host.attempts, 1, "the second delivery waits for the first to commit");
    host.release();
    await Promise.all(deliveries);
  } finally {
    host.release();
    root.unmount();
  }

  host.setEpoch(journal, 2);
  const recovered = await openRoot(host, journal, 2, options);
  try {
    const payloads = outcomes.map((entry) => recovered.store.deliveryFor(entry.seq)?.payload);
    assertEquals<unknown>(payloads, [1, 2].map((value) => ({ sets: [{ key: countKey, value }] })));
    let callbacks = 0;
    for (const entry of outcomes) {
      await recovered.runtime.deliver(entry, () => callbacks++);
    }
    assertEquals(callbacks, 0);
    assertEquals(host.attempts, 2);
  } finally {
    recovered.unmount();
  }
});

// A second host client shares the same journal without sharing the first client's in-flight calls.
class HostClient extends FakeHost {
  constructor(readonly server: FakeHost) {
    super();
  }

  override append(req: AppendRequest) {
    return this.server.append(req);
  }

  override fold(req: FoldRequest) {
    return this.server.fold(req);
  }
}

for (const shared of [true, false]) {
  Deno.test(`racing roots converge on the recorded delivery (${shared ? "shared host" : "separate clients"})`, async () => {
    const host = new PausedHost();
    const entry = resultEntry(host);
    const first = await openRoot(host, journal, 1, options);
    const root = await openRoot(shared ? host : new HostClient(host), journal, 1, options);
    const firstSeen: number[] = [];
    const secondSeen: number[] = [];
    const firstSubmitted: Promise<void>[] = [];
    const secondSubmitted: Promise<void>[] = [];
    try {
      first.render(
        <DeliveryCounter entry={entry} seen={firstSeen} run={(set) => set(17)} submitted={firstSubmitted} />,
      );
      await settle(first);
      assertEquals(host.attempts, 1);
      root.render(
        <DeliveryCounter
          entry={entry}
          seen={secondSeen}
          run={(set) => set(99)}
          submitted={secondSubmitted}
        />,
      );
      await settle(root);
      assertEquals(firstSeen, [0]);
      assertEquals(secondSeen, [0]);
      assertEquals(host.attempts, shared ? 1 : 2);
      assertEquals(host.journalEntries(journal), [entry]);
      if (shared) {
        assertStrictEquals(first.runtime.host, root.runtime.host);
        assertStrictEquals(firstSubmitted[0], secondSubmitted[0]);
      }

      host.release();
      await Promise.all([firstSubmitted[0], secondSubmitted[0]]);
      await settle(first, root);
      const recorded = first.store.deliveryFor(entry.seq);
      assert(recorded);
      assertEquals<unknown>(recorded.payload, { sets: [{ key: countKey, value: 17 }] });
      assertEquals(root.store.deliveryFor(entry.seq), recorded);
      assertEquals(firstSeen.at(-1), 17);
      assertEquals(secondSeen.at(-1), 17);
      assertEquals(host.journalEntries(journal), [entry, recorded]);
    } finally {
      host.release();
      first.unmount();
      root.unmount();
    }
  });
}

Deno.test("Advance fires after commit, once across StrictMode, remount and recovery", async () => {
  const host = new PausedHost("read");
  const first = createRoot(host, journal, 1, { ...options, strict: true });
  let calls = 0;
  const seen: number[] = [];
  const blocked = new Promise<never>(() => {});
  function Block(): never {
    return use(blocked);
  }
  function Counter({ revision, id, attempt }: { revision: number; id?: number; attempt?: number }) {
    const [count, set] = useAgentState<number>("count", 0);
    useLayoutEffect(() => {
      seen.push(count);
    });
    return (
      <Advance
        key={revision}
        name="next"
        id={id}
        attempt={attempt}
        set={() => {
          calls++;
          set((previous) => previous + 1);
        }}
      />
    );
  }

  try {
    first.render(
      <Suspense fallback={null}>
        <Counter revision={0} />
        <Block />
      </Suspense>,
    );
    await settle(first);
    assertEquals(seen, []);
    assertEquals(host.attempts, 0);

    first.render(<Counter revision={0} />);
    await settle(first);
    assertEquals(host.attempts, 1);
    assertEquals(calls, 0);
    host.release();
    await settle(first);
    assertEquals(seen[0], 0);
    assertEquals(seen.at(-1), 1);
    first.render(<Counter revision={1} />);
    await settle(first);
    assertEquals(calls, 1);
    const marker = first.store.first(advanceKey(scope, "next"), "read");
    assert(marker);
    assertEquals(marker.payload, { value: null });
    const delivery = first.store.deliveryFor(marker.seq);
    assert(delivery);
    assertEquals<unknown>(delivery.payload, { sets: [{ key: countKey, value: 1 }] });
    assertEquals(host.journalEntries(journal), [marker, delivery]);
    assertEquals(host.requests("append").length, 2);

    first.render(<Counter revision={1} id={1} />);
    await settle(first);
    first.render(<Counter revision={1} id={1} attempt={1} />);
    await settle(first);
    assertEquals(calls, 3);
    assertEquals(seen.at(-1), 3);
  } finally {
    host.release();
    first.unmount();
  }

  const root = await openRoot(host, journal, 1, { ...options, strict: true });
  try {
    seen.length = 0;
    root.render(<Counter revision={2} id={1} attempt={1} />);
    await settle(root);
    assertEquals(seen[0], 3);
    assertEquals(calls, 3);
    assertEquals(host.journalEntries(journal).map((item) => item.kind), [
      "read",
      "delivery",
      "read",
      "delivery",
      "read",
      "delivery",
    ]);
  } finally {
    root.unmount();
  }
});

Deno.test("a callback that throws records an empty delivery and is not retried", async () => {
  const host = new FakeHost();
  const entry = resultEntry(host);
  const root = await openRoot(host, journal, 1, options);
  const error = new Error("callback failed after setting state");
  const errors = captureErrors();
  const seen: number[] = [];
  let calls = 0;
  try {
    root.render(
      <DeliveryCounter
        entry={entry}
        seen={seen}
        run={(set) => {
          calls++;
          set(1);
          throw error;
        }}
      />,
    );
    await settle(root);
    const delivery = root.store.deliveryFor(entry.seq);
    assert(delivery);
    assertEquals(delivery.payload, { sets: [] });
    assertEquals(host.journalEntries(journal), [entry, delivery]);
    assertEquals(seen.at(-1), 0);
    assertEquals(calls, 1);
    assertEquals(errors.seen, [["Agent callback threw", error]]);
  } finally {
    root.unmount();
    errors.restore();
  }
});

for (const classRender of [false, true]) {
  Deno.test(`useAgentState refuses a set during ${classRender ? "class" : "function"} render`, async () => {
    const host = new FakeHost();
    const errors: unknown[] = [];
    const root = createRoot(host, journal, 1, { ...options, onUncaughtError: (error) => errors.push(error) });
    class ClassWriter extends Component<{ set: CounterSet }> {
      override render() {
        this.props.set(1);
        return null;
      }
    }
    function Counter() {
      const [, set] = useAgentState<number>("count", 0);
      if (classRender) return <ClassWriter set={set} />;
      set(1);
      return null;
    }
    try {
      root.render(<Counter />);
      await settle(root);
      assertEquals(errors.length, 1);
      assertInstanceOf(errors[0], Error);
      assertEquals(errors[0].message, "useAgentState cannot set state during render");
      assertEquals(host.requests("append"), []);
    } finally {
      root.unmount();
    }
  });
}
