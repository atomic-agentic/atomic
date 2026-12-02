import { assert, assertEquals } from "@std/assert";
import { Component, type ReactNode, Suspense, useLayoutEffect } from "react";
import { HostError, type Json, type Key, type ToolRef } from "../host.ts";
import { Effect } from "./elements.tsx";
import { files, result, shell, signal, sleep, step } from "./reads.ts";
import { type AtomalRoot, createRoot, openRoot } from "./root.ts";
import { ScopePath } from "./runtime.ts";
import { ReadsHost } from "./testing/reads_host.ts";

const sink: ToolRef = { name: "sink", binding: { channel: "test" } };

const tick = () => new Promise<void>((resolve) => setTimeout(resolve, 5));

// Use the real scheduler, including React's throttling of Suspense reveals.
async function waitFor(ready: () => boolean, description: string): Promise<void> {
  const deadline = performance.now() + 2_000;
  while (!ready()) {
    assert(performance.now() < deadline, `timed out waiting for ${description}`);
    await tick();
  }
}

async function close(host: ReadsHost, ...roots: AtomalRoot[]): Promise<void> {
  for (const root of roots) root.unmount();
  host.shutdown();
  await Promise.all(roots.map((root) => root.idle()));
}

class Boundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  override state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  override render() {
    return this.state.failed ? null : this.props.children;
  }
}

Deno.test("a discarded StrictMode render records its step once, and duplicate readers replay it", async () => {
  const host = new ReadsHost();
  const root = createRoot(host, "j", 1, { strict: true });
  const work = Promise.withResolvers<string>();
  const key = [{ name: "j" }, { name: "scan" }];
  let calls = 0;
  let fallbackCommitted = false;
  let replacementCommitted = false;
  const attempted = new Set<string>();
  const rendered: string[] = [];
  const committed = new Set<string>();

  function Reader({ label }: { label: string }) {
    attempted.add(label);
    const value = step("scan", () => {
      calls++;
      return work.promise;
    });
    rendered.push(value);
    useLayoutEffect(() => {
      committed.add(label);
    }, [label]);
    return null;
  }
  function Fallback() {
    useLayoutEffect(() => {
      fallbackCommitted = true;
    }, []);
    return null;
  }
  function Replacement() {
    useLayoutEffect(() => {
      replacementCommitted = true;
    }, []);
    return null;
  }

  try {
    root.render(
      <>
        <Suspense fallback={<Fallback />}>
          <Reader label="discarded" />
        </Suspense>
        <Suspense fallback={null}>
          <Reader label="also discarded" />
        </Suspense>
      </>,
    );
    await waitFor(() => attempted.size === 2 && fallbackCommitted, "both readers of the pending step");
    assertEquals(calls, 1);
    root.render(<Replacement />);
    await waitFor(() => replacementCommitted, "the replacement tree");
    assertEquals(committed.size, 0);

    work.resolve("found");
    await waitFor(() => root.store.first(key, "read") !== undefined, "the discarded read to be recorded");
    root.render(
      <Suspense fallback={null}>
        <Reader label="left" />
        <Reader label="right" />
      </Suspense>,
    );
    await waitFor(() => committed.size === 2, "both readers to commit");
    assertEquals(committed, new Set(["left", "right"]));
    assertEquals(rendered, ["found", "found", "found", "found"]);
    assertEquals(calls, 1);
    assertEquals(host.requests("append").flatMap((req) => req.entries), [
      { kind: "read", key, payload: { value: "found" } },
    ]);
  } finally {
    await close(host, root);
  }
});

Deno.test("openRoot replays a recorded step on its first render without any Suspense fallback", async () => {
  const host = new ReadsHost();
  const key = [{ name: "j" }, { name: "nested" }, { name: "scan", id: "9", attempt: 1 }];
  await host.append({ journal: "j", epoch: 1, entries: [{ key, kind: "read", payload: { value: null } }] });
  const root = await openRoot(host, "j", 1);
  let calls = 0;
  let fallbackRenders = 0;
  const committed: Json[] = [];
  function Reader() {
    const value = step("scan", async () => {
      calls++;
      return "computed";
    }, { id: 9, attempt: 1 });
    useLayoutEffect(() => {
      committed.push(value);
    }, [value]);
    return null;
  }
  function Fallback() {
    fallbackRenders++;
    return null;
  }

  try {
    root.render(
      <Suspense fallback={<Fallback />}>
        <ScopePath segment={{ name: "nested" }}>
          <Reader />
        </ScopePath>
      </Suspense>,
    );
    await waitFor(() => committed.length > 0, "the recovered read to commit");
    assertEquals(committed, [null]);
    assertEquals(calls, 0);
    assertEquals(fallbackRenders, 0);
    assertEquals(host.requests("append").length, 1);
  } finally {
    await close(host, root);
  }
});

Deno.test("a step error is recorded and reaches the boundary with the same name and message after recovery", async () => {
  const host = new ReadsHost();
  const caught: unknown[] = [];
  const options = { onCaughtError: (error: unknown) => caught.push(error) };
  const root = createRoot(host, "j", 1, options);
  const roots = [root];
  let calls = 0;
  function Fail() {
    step("scan", async () => {
      calls++;
      throw new RangeError("read exceeds the limit");
    });
    return null;
  }
  const renderFailure = (target: AtomalRoot) => {
    target.render(
      <Boundary>
        <Suspense fallback={null}>
          <Fail />
        </Suspense>
      </Boundary>,
    );
  };

  try {
    renderFailure(root);
    await waitFor(() => caught.length > 0, "the error boundary");
    assertEquals(host.journalEntries("j").map(({ kind, key, payload }) => ({ kind, key, payload })), [{
      kind: "error",
      key: [{ name: "j" }, { name: "scan" }],
      payload: { name: "RangeError", message: "read exceeds the limit" },
    }]);
    root.unmount();
    const recovered = await openRoot(host, "j", 1, options);
    roots.push(recovered);
    renderFailure(recovered);
    await waitFor(() => caught.length > 1, "the recovered error boundary");
    assertEquals(calls, 1);
    assertEquals(host.requests("append").length, 1);
    assertEquals(caught.length, 2);
    for (const error of caught) {
      assert(error instanceof Error);
      assertEquals(error.name, "RangeError");
      assertEquals(error.message, "read exceeds the limit");
    }
  } finally {
    await close(host, ...roots);
  }
});

Deno.test("an append failure reaches the boundary without publishing or journaling the computed value", async () => {
  const host = new ReadsHost();
  const caught: unknown[] = [];
  const root = createRoot(host, "j", 1, { onCaughtError: (error) => caught.push(error) });
  const failure = new HostError("stale-epoch", "the journal was reclaimed");
  host.failNext("append", failure);
  const committed: number[] = [];
  function Reader() {
    const value = step("scan", async () => 42);
    useLayoutEffect(() => {
      committed.push(value);
    }, [value]);
    return null;
  }

  try {
    root.render(
      <Boundary>
        <Suspense fallback={null}>
          <Reader />
        </Suspense>
      </Boundary>,
    );
    await waitFor(() => caught.length > 0, "the rejected append to reach the boundary");
    assertEquals(caught, [failure]);
    assertEquals(committed, []);
    assertEquals(host.journalEntries("j"), []);
    assertEquals(host.requests("append").length, 1);
  } finally {
    await close(host, root);
  }
});

Deno.test("two runtimes racing the same read both commit the first recorded value", async () => {
  const host = new ReadsHost();
  const slowRoot = createRoot(host, "j", 1);
  const fastRoot = createRoot(host, "j", 1);
  const slow = Promise.withResolvers<string>();
  const fast = Promise.withResolvers<string>();
  const started: string[] = [];
  const committed: [string, string][] = [];
  function Reader({ label, work }: { label: string; work: Promise<string> }) {
    const value = step("scan", () => {
      started.push(label);
      return work;
    });
    useLayoutEffect(() => {
      committed.push([label, value]);
    }, [label, value]);
    return null;
  }

  try {
    slowRoot.render(
      <Suspense fallback={null}>
        <Reader label="slow" work={slow.promise} />
      </Suspense>,
    );
    fastRoot.render(
      <Suspense fallback={null}>
        <Reader label="fast" work={fast.promise} />
      </Suspense>,
    );
    await waitFor(() => started.length >= 2, "both racing reads to start");
    assertEquals(started.toSorted(), ["fast", "slow"]);
    fast.resolve("winner");
    await waitFor(() => committed.length > 0, "the first read to commit");
    slow.resolve("loser");
    await waitFor(() => committed.length > 1, "the second read to commit");
    assertEquals(committed, [["fast", "winner"], ["slow", "winner"]]);
    assertEquals(host.requests("append").flatMap((req) => req.entries.map((entry) => entry.payload)), [
      { value: "winner" },
      { value: "loser" },
    ]);
    assertEquals(host.journalEntries("j").map((entry) => entry.payload), [{ value: "winner" }]);
  } finally {
    await close(host, slowRoot, fastRoot);
  }
});

Deno.test("a ten-minute sleep leaves a sibling boundary and another root free to commit", async () => {
  const host = new ReadsHost();
  const root = createRoot(host, "j", 1, { watchMs: 1000 });
  const other = createRoot(host, "other", 1);
  const key = [{ name: "j" }, { name: "sleeping" }, { name: "pause", attempt: 2 }];
  const durationMs = 10 * 60_000;
  function Sleeping() {
    sleep("pause", durationMs, { attempt: 2 });
    return <Effect name="awake" tool={sink} input={null} />;
  }
  function App({ sibling }: { sibling: string }) {
    return (
      <>
        <Suspense fallback={null}>
          <ScopePath segment={{ name: "sleeping" }}>
            <Sleeping />
          </ScopePath>
        </Suspense>
        <Suspense fallback={null}>
          <ScopePath segment={{ name: "ready" }}>
            <Effect name={sibling} tool={sink} input={null} />
          </ScopePath>
        </Suspense>
      </>
    );
  }

  try {
    root.render(<App sibling="sibling" />);
    await waitFor(() => host.keys("propose").includes("ready/sibling"), "the sibling's proposal");
    other.render(<Effect name="outside" tool={sink} input={null} />);
    await waitFor(() => host.keys("propose").includes("outside"), "the other root's proposal");
    root.render(<App sibling="sibling-update" />);
    await waitFor(() => host.keys("propose").includes("ready/sibling-update"), "the sibling's update");
    await Promise.all([root.idle(), other.idle()]);
    assertEquals(host.requests("setTimer"), [{ journal: "j", epoch: 1, key, durationMs }]);
    assertEquals(host.keys("propose"), ["ready/sibling", "outside", "ready/sibling-update"]);
    assertEquals(root.store.first(key, "timer"), undefined);

    const fired = host.fire(key);
    await waitFor(() => host.keys("propose").includes("sleeping/awake"), "the sleeping scope's proposal");
    await root.idle();
    assertEquals(root.store.entries(key, "timer"), [fired]);
    assertEquals(host.requests("setTimer").length, 1);
    assertEquals(host.keys("propose"), [
      "ready/sibling",
      "outside",
      "ready/sibling-update",
      "sleeping/awake",
    ]);
  } finally {
    await close(host, root, other);
  }
});

Deno.test("signal subscribes once and re-renders with each ordered batch without replaying a message twice", async () => {
  const host = new ReadsHost();
  const root = await openRoot(host, "j", 1, { watchMs: 1000 });
  const key = [{ name: "j" }, { name: "inbox" }, { name: "updates" }];
  const snapshots: Json[][] = [];
  let fallbackRenders = 0;
  function Reader() {
    const messages = signal("updates");
    useLayoutEffect(() => {
      snapshots.push(messages);
    }, [messages]);
    return null;
  }
  function Fallback() {
    fallbackRenders++;
    return null;
  }

  try {
    root.render(
      <Suspense fallback={<Fallback />}>
        <ScopePath segment={{ name: "inbox" }}>
          <Reader />
        </ScopePath>
      </Suspense>,
    );
    await waitFor(() => snapshots.length > 0, "the initial signal reader commit");
    const first = host.post(key, "updates", ["a", "b"]);
    await waitFor(() => snapshots.some((batch) => batch.length === 2), "the first signal batch");
    const second = host.post(key, "updates", ["c"]);
    await waitFor(() => snapshots.some((batch) => batch.length === 3), "the second signal batch");
    assertEquals(snapshots, [[], ["a", "b"], ["a", "b", "c"]]);
    assertEquals(host.requests("readSignals"), [{ journal: "j", epoch: 1, key, channel: "updates" }]);
    assertEquals(root.store.entries(key, "signal"), [first, second]);
    assertEquals(fallbackRenders, 0);
  } finally {
    await close(host, root);
  }
});

Deno.test("result returns undefined until a host outcome arrives and never suspends", async () => {
  const host = new ReadsHost();
  const root = createRoot(host, "j", 1, { watchMs: 1000 });
  const key: Key = [{ name: "j" }, { name: "send", id: "4", attempt: 3 }];
  const outcomes: ReturnType<typeof result>[] = [];
  let fallbackRenders = 0;
  function Reader() {
    const outcome = result("send", { id: 4, attempt: 3 });
    useLayoutEffect(() => {
      outcomes.push(outcome);
    }, [outcome]);
    return null;
  }
  function Fallback() {
    fallbackRenders++;
    return null;
  }

  try {
    root.render(
      <Suspense fallback={<Fallback />}>
        <Reader />
      </Suspense>,
    );
    await waitFor(() => outcomes.length > 0, "the initial result reader commit");
    assertEquals(outcomes, [undefined]);
    host.hostAppend("j", {
      kind: "outcome",
      key,
      payload: { status: "done", value: false, outcomeId: "o-1" },
    });
    await waitFor(() => outcomes.length > 1, "the outcome to render");
    assertEquals(outcomes, [undefined, { status: "done", value: false, id: "o-1" }]);
    assertEquals(fallbackRenders, 0);
  } finally {
    await close(host, root);
  }
});

Deno.test("beforeRead can suspend a recovered step once and then return its recorded value", async () => {
  const host = new ReadsHost();
  const key = [{ name: "j" }, { name: "scan" }];
  await host.append({
    journal: "j",
    epoch: 1,
    entries: [{ key, kind: "read", payload: { value: "recorded" } }],
  });
  const pause = Promise.withResolvers<void>();
  const hooks: Key[] = [];
  const root = await openRoot(host, "j", 1, {
    chaos: {
      beforeRead(readKey) {
        hooks.push(readKey);
        return pause.promise;
      },
    },
  });
  const committed: string[] = [];
  let calls = 0;
  let fallbackCommitted = false;
  function Reader({ label }: { label: string }) {
    const value = step("scan", async () => {
      calls++;
      return "recomputed";
    });
    useLayoutEffect(() => {
      committed.push(`${label}:${value}`);
    }, [label, value]);
    return null;
  }
  function Fallback() {
    useLayoutEffect(() => {
      fallbackCommitted = true;
    }, []);
    return null;
  }

  try {
    root.render(
      <Suspense fallback={<Fallback />}>
        <Reader label="initial" />
      </Suspense>,
    );
    await waitFor(() => fallbackCommitted, "the injected suspension");
    assertEquals(committed, []);
    pause.resolve();
    await waitFor(() => committed.length > 0, "the suspended read to resume");
    root.render(
      <Suspense fallback={<Fallback />}>
        <Reader label="next" />
      </Suspense>,
    );
    await waitFor(() => committed.length > 1, "the next read to commit");
    assertEquals(committed, ["initial:recorded", "next:recorded"]);
    assertEquals(hooks, [key]);
    assertEquals(calls, 0);
    assertEquals(host.requests("append").length, 1);
  } finally {
    await close(host, root);
  }
});

Deno.test("files and shell bind the journal and memoize argument keys through sequential suspensions", async () => {
  const host = new ReadsHost((request) => {
    if (request.connector === "files") {
      return { connector: "files", files: request.paths.map((path) => ({ path, content: null })) };
    }
    if (request.connector === "shell") {
      return { connector: "shell", code: 3, stdout: String(request.timeoutMs), stderr: "stderr" };
    }
    throw new Error(`unexpected connector: ${request.connector}`);
  });
  const root = createRoot(host, "j", 1);
  const committed: Json[] = [];
  function Reader() {
    const contents: ReturnType<typeof files>[] = [];
    for (const path of ["a", "b", "a"]) contents.push(files([path]));
    const first = shell(["test"], { timeoutMs: 10 });
    const second = shell(["test"], { timeoutMs: 20 });
    const explicit = shell(["test"], { name: "command", id: 7, attempt: 2 });
    useLayoutEffect(() => {
      committed.push({ contents, first, second, explicit });
    });
    return null;
  }

  try {
    root.render(
      <Suspense fallback={null}>
        <Reader />
      </Suspense>,
    );
    await waitFor(() => committed.length > 0, "every sequential read to commit");
    assertEquals(committed, [{
      contents: [[{ path: "a", content: null }], [{ path: "b", content: null }], [{
        path: "a",
        content: null,
      }]],
      first: { code: 3, stdout: "10", stderr: "stderr" },
      second: { code: 3, stdout: "20", stderr: "stderr" },
      explicit: { code: 3, stdout: "undefined", stderr: "stderr" },
    }]);
    assertEquals(host.requests("read"), [
      { journal: "j", connector: "files", paths: ["a"] },
      { journal: "j", connector: "files", paths: ["b"] },
      { journal: "j", connector: "shell", args: ["test"], timeoutMs: 10 },
      { journal: "j", connector: "shell", args: ["test"], timeoutMs: 20 },
      { journal: "j", connector: "shell", args: ["test"] },
    ]);
    const names = host.journalEntries("j").map((entry) => entry.key.at(-1));
    assertEquals(names.map((segment) => segment?.name), ["files", "files", "shell", "shell", "command"]);
    for (const segment of names.slice(0, 4)) {
      assert(segment?.id !== undefined);
      assert(/^[0-9a-f]{8}$/.test(segment.id));
    }
    assertEquals(names[4], { name: "command", id: "7", attempt: 2 });
  } finally {
    await close(host, root);
  }
});
