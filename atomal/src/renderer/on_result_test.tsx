import { assert, assertEquals } from "@std/assert";
import { Profiler } from "react";
import type { EffectElementProps } from "./elements.tsx";
import { Effect } from "./elements.tsx";
import { createRoot, openRoot } from "./root.ts";
import { stateKey } from "./runtime.ts";
import { useAgentState } from "./state.ts";
import { FakeHost } from "./testing/fake_host.ts";

const journal = "on-result";
const key = [{ name: journal }, { name: "write", id: "record", attempt: 2 }];

async function waitFor(ready: () => boolean): Promise<void> {
  const deadline = performance.now() + 5_000;
  while (!ready()) {
    assert(performance.now() < deadline, "timed out waiting for an effect commit");
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
}

Deno.test("Effect delivers its outcome once after commit and recovers the callback's state", async () => {
  const host = new FakeHost();
  const onResults: Parameters<NonNullable<EffectElementProps["onResult"]>>[0][] = [];
  const errors: unknown[] = [];
  let commits = 0;
  let countAtCommit = -1;

  function App() {
    const [count, setCount] = useAgentState<number>("count", 0);
    return (
      <Profiler
        id="effect-result"
        onRender={() => {
          countAtCommit = count;
          commits++;
        }}
      >
        <Effect
          name="write"
          id="record"
          attempt={2}
          tool={{ name: "write", binding: null }}
          input={null}
          onResult={(outcome) => {
            onResults.push(outcome);
            setCount((n) => n + 1);
          }}
        />
      </Profiler>
    );
  }

  const options = { watchMs: 5, onUncaughtError: (error: unknown) => errors.push(error) };
  const live = createRoot(host, journal, 1, options);
  let recovery: typeof live | undefined;
  try {
    live.render(<App />);
    await waitFor(() => host.requests("propose").length === 1);
    assertEquals(countAtCommit, 0);
    assertEquals(onResults, []);
    assertEquals(host.requests("append"), []);

    // An outcome under another attempt must not start this callback.
    host.hostAppend(journal, {
      key: [key[0], { ...key[1], attempt: 1 }],
      kind: "outcome",
      payload: { status: "failed", outcomeId: "other-attempt" },
    });
    const outcome = host.hostAppend(journal, {
      key,
      kind: "outcome",
      payload: { status: "done", value: { written: true }, outcomeId: "write-outcome" },
    });
    await waitFor(() => countAtCommit === 1);
    assertEquals(onResults, [{ status: "done", value: { written: true } }]);

    for (let render = 0; render < 2; render++) {
      const before = commits;
      live.render(<App />);
      await waitFor(() => commits > before);
    }
    const deliveries = host.journalEntries(journal).filter((entry) => entry.kind === "delivery");
    assertEquals<unknown>(deliveries.map(({ key, answers, payload }) => ({ key, answers, payload })), [{
      key,
      answers: outcome.seq,
      payload: { sets: [{ key: stateKey([key[0]], "count"), value: 1 }] },
    }]);
    assertEquals(onResults, [{ status: "done", value: { written: true } }]);
    assertEquals(host.requests("append").length, 1);

    live.unmount();
    await live.idle();
    host.setEpoch(journal, 2);
    const before = commits;
    countAtCommit = -1;
    recovery = await openRoot(host, journal, 2, options);
    recovery.render(<App />);
    await waitFor(() => commits > before);
    await recovery.idle();
    assertEquals(countAtCommit, 1);
    assertEquals(onResults, [{ status: "done", value: { written: true } }]);
    assertEquals(host.requests("append").length, 1);
    assertEquals([...live.issues, ...recovery.issues, ...errors], []);
  } finally {
    live.unmount();
    recovery?.unmount();
    await Promise.all([live.idle(), recovery?.idle()]);
    host.shutdown();
  }
});

Deno.test("Effect throws a rejected delivery into the next render", async () => {
  const host = new FakeHost();
  const failure = new Error("delivery append refused");
  const errors: unknown[] = [];
  const root = createRoot(host, journal, 1, {
    watchMs: 5,
    onUncaughtError: (error) => errors.push(error),
    deliver: () => () => Promise.reject(failure),
  });
  try {
    root.render(
      <Effect
        name="write"
        id="record"
        attempt={2}
        tool={{ name: "write", binding: null }}
        input={null}
        onResult={() => {}}
      />,
    );
    await waitFor(() => host.requests("propose").length === 1);
    assertEquals(errors, []);
    host.hostAppend(journal, { key, kind: "outcome", payload: { status: "done", outcomeId: "done" } });
    await waitFor(() => errors.length > 0);
    assertEquals(errors, [failure]);
  } finally {
    root.unmount();
    await root.idle();
    host.shutdown();
  }
});
