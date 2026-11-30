// Requests are issued from the commit phase only, and what happens to a committed request when its
// tree is hidden, removed, replaced by an error boundary or remounted.
//
// These tests run on React's real scheduler, so they wait for it with `settle` rather than `act`.
// A reveal after a Suspense fallback can be throttled by up to 300 ms, hence the longer waits there.

import { assert, assertEquals } from "@std/assert";
import { Component, type ReactNode, StrictMode, Suspense, use, useState } from "react";
import type { ToolRef } from "../host.ts";
import type { Child, RequestInstance } from "./host_config.ts";
import { Effect, Prompt } from "./elements.tsx";
import { type AtomalRoot, createRoot } from "./root.ts";
import { EffectConflict, ScopePath } from "./runtime.ts";
import { FakeHost } from "./testing/fake_host.ts";

const sink: ToolRef = { name: "sink", binding: { channel: "test" } };

const tick = (ms = 0) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Lets React's scheduler run, then waits for every host call to settle. */
async function settle(root: AtomalRoot, ms = 60): Promise<void> {
  await tick(ms);
  await root.idle();
}

function deferred<T>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

function setup(retry = true): { host: FakeHost; root: AtomalRoot } {
  const host = new FakeHost();
  return { host, root: createRoot(host, "bead-1", 1, { retry }) };
}

/** Every effect instance in the committed tree, in order. */
function committedEffects(root: AtomalRoot): RequestInstance[] {
  const out: RequestInstance[] = [];
  const walk = (children: readonly Child[]) => {
    for (const child of children) {
      if (child.kind === "request" && child.current.operation.type === "atomal-effect") out.push(child);
      else if (child.kind === "prompt") walk(child.children);
    }
  };
  walk(root.container.children);
  return out;
}

class Boundary extends Component<{ children?: ReactNode; fallback?: ReactNode }, { error: unknown }> {
  override state = { error: null as unknown };
  static getDerivedStateFromError(error: unknown) {
    return { error };
  }
  override render() {
    return this.state.error !== null ? (this.props.fallback ?? null) : this.props.children;
  }
}

// (a) The acceptance test.
Deno.test("a render discarded before commit issues nothing; letting it commit issues exactly one", async () => {
  const { host, root } = setup();
  const read = deferred<string>();
  let renders = 0;
  function Send() {
    renders++;
    return <Effect name="send" tool={sink} input={{ text: "hello" }} />;
  }
  function Reader() {
    use(read.promise);
    return null;
  }
  root.render(
    <Suspense fallback={null}>
      <Send />
      <Reader />
    </Suspense>,
  );
  await settle(root, 100);
  assert(renders >= 1, "the effect element was rendered");
  assertEquals(committedEffects(root).length, 0);
  assertEquals(host.keys("propose"), []);

  read.resolve("ok");
  await settle(root, 400);
  assertEquals(host.keys("propose"), ["send"]);
  assertEquals(host.requests("propose")[0], {
    journal: "bead-1",
    epoch: 1,
    key: [{ name: "bead-1" }, { name: "send" }],
    tool: sink,
    input: { text: "hello" },
  });
  root.unmount();
  await root.idle();
});

Deno.test("a render that throws into a boundary issues nothing for its siblings", async () => {
  const { host, root } = setup();
  let throws = 0;
  function Thrower(): ReactNode {
    throws++;
    throw new Error("refused in render");
  }
  root.render(
    <Boundary key="first">
      <Effect name="sibling" tool={sink} input={1} />
      <Thrower />
    </Boundary>,
  );
  await settle(root);
  assert(throws >= 2, `React retried the render (${throws} renders)`);
  assertEquals(host.keys("propose"), []);

  root.render(
    <Boundary key="second">
      <Effect name="sibling" tool={sink} input={1} />
    </Boundary>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["sibling"]);
  root.unmount();
  await root.idle();
});

// (b)
Deno.test("StrictMode renders twice and issues one proposal", async () => {
  const { host, root } = setup();
  let renders = 0;
  function Send() {
    renders++;
    return <Effect name="send" tool={sink} input="x" />;
  }
  root.render(
    <StrictMode>
      <Send />
    </StrictMode>,
  );
  await settle(root);
  assertEquals(renders, 2);
  assertEquals(host.keys("propose"), ["send"]);

  root.render(
    <StrictMode>
      <Send />
    </StrictMode>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["send"], "an unchanged re-render proposes nothing");
  root.unmount();
  await root.idle();
});

// (c)
Deno.test("a committed effect whose boundary suspends again is hidden, not held, and not proposed again", async () => {
  const { host, root } = setup();
  const reads = new Map<number, Promise<string>>([[0, Promise.resolve("r0")]]);
  const later = deferred<string>();
  reads.set(1, later.promise);
  let setStep!: (n: number) => void;
  function Reader({ step }: { step: number }) {
    use(reads.get(step)!);
    return null;
  }
  function App() {
    const [step, set] = useState(0);
    setStep = set;
    return (
      <Suspense fallback={null}>
        <Effect name="send" tool={sink} input="x" />
        <Reader step={step} />
      </Suspense>
    );
  }
  root.render(<App />);
  await settle(root, 400);
  assertEquals(host.keys("propose"), ["send"]);
  const [send] = committedEffects(root);
  assertEquals(send.hidden, false);

  setStep(1);
  await settle(root, 100);
  assertEquals(send.hidden, true, "the boundary hid its committed content");
  assertEquals(committedEffects(root), [send], "hidden content stays in the committed tree");
  assertEquals(host.holds(), []);
  assertEquals(host.stage(send.current.key), "proposed");

  later.resolve("r1");
  await settle(root, 400);
  assertEquals(send.hidden, false);
  assertEquals(host.keys("propose"), ["send"], "revealing proposes nothing");
  assertEquals(host.holds(), []);
  root.unmount();
  await root.idle();
});

// (d)
Deno.test("removal from the committed tree holds the request, also inside a removed subtree", async () => {
  const { host, root } = setup();
  root.render(
    <>
      <Effect name="direct" tool={sink} input={1} />
      <Prompt>
        Review the change.
        <Effect name="nested" tool={sink} input={2} />
      </Prompt>
    </>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["direct", "nested"]);

  root.render(null);
  await settle(root);
  assertEquals(host.holds().sort(), ["direct:held", "nested:held"]);
  assertEquals(host.keys("propose"), ["direct", "nested"]);
  assertEquals(host.stage([{ name: "bead-1" }, { name: "nested" }]), "held");
  root.unmount();
  await root.idle();
});

// (e)
Deno.test("a key change holds the old request and proposes the new one", async () => {
  const { host, root } = setup();
  let setRound!: (r: string) => void;
  function App() {
    const [round, set] = useState("r0");
    setRound = set;
    return <Effect key={round} name="merge" id={round} tool={sink} input={{ round }} />;
  }
  root.render(<App />);
  await settle(root);
  setRound("r1");
  await settle(root);
  assertEquals(
    host.calls.map((c) => c.method),
    ["propose", "hold", "propose"],
    "the old instance is removed in the mutation phase, before the new one mounts",
  );
  assertEquals(host.keys("propose"), ["merge#r0", "merge#r1"]);
  assertEquals(host.holds(), ["merge#r0:held"]);
  root.unmount();
  await root.idle();
});

Deno.test("a props change that changes the key holds the old request and proposes the new one", async () => {
  const { host, root } = setup();
  let setRound!: (r: number) => void;
  function App() {
    const [round, set] = useState(0);
    setRound = set;
    return <Effect name="merge" attempt={round} tool={sink} input={1} />;
  }
  root.render(<App />);
  await settle(root);
  const [instance] = committedEffects(root);
  setRound(1);
  await settle(root);
  assertEquals(committedEffects(root), [instance], "the same instance, updated in place");
  assertEquals(host.keys("propose"), ["merge@0", "merge@1"]);
  assertEquals(host.holds(), ["merge@0:held"]);
  root.unmount();
  await root.idle();
});

Deno.test("a remount under the same request key holds it and brings it back", async () => {
  const { host, root } = setup();
  let setRound!: (r: string) => void;
  function App() {
    const [round, set] = useState("r0");
    setRound = set;
    return <Effect key={round} name="merge" tool={sink} input={1} />;
  }
  root.render(<App />);
  await settle(root);
  setRound("r1");
  await settle(root);
  assertEquals(host.keys("propose"), ["merge", "merge"]);
  assertEquals(host.holds(), ["merge:held", "merge:back"]);
  assertEquals(host.stage([{ name: "bead-1" }, { name: "merge" }]), "proposed");
  assertEquals(root.issues, []);
  root.unmount();
  await root.idle();
});

// (f)
Deno.test("an error boundary that replaces a committed subtree holds the effects inside it", async () => {
  const { host, root } = setup();
  let setBroken!: (b: boolean) => void;
  function Bomb() {
    const [broken, set] = useState(false);
    setBroken = set;
    if (broken) throw new Error("budget exceeded");
    return null;
  }
  root.render(
    <>
      <Boundary fallback={<Effect name="report" tool={sink} input="failed" />}>
        <ScopePath segment={{ name: "triage" }}>
          <Effect name="mitigate" tool={sink} input={1} />
          <Bomb />
        </ScopePath>
      </Boundary>
      <Effect name="outside" tool={sink} input={2} />
    </>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["triage/mitigate", "outside"]);

  setBroken(true);
  await settle(root);
  assertEquals(host.holds(), ["triage/mitigate:held"]);
  assertEquals(host.keys("propose"), ["triage/mitigate", "outside", "report"]);
  root.unmount();
  await root.idle();
});

// (g)
Deno.test("a boundary suspended on a read that never resolves does not block its sibling's commit", async () => {
  const { host, root } = setup();
  const never = new Promise<string>(() => {});
  let addRight!: (n: number) => void;
  function Right() {
    const [n, set] = useState(1);
    addRight = set;
    return (
      <>{Array.from({ length: n }, (_, i) => <Effect key={i} name="right" id={i} tool={sink} input={i} />)}</>
    );
  }
  function NeverReady(): ReactNode {
    use(never);
    return <Effect name="never" tool={sink} input={0} />;
  }
  root.render(
    <>
      <Suspense fallback={null}>
        <ScopePath segment={{ name: "A" }}>
          <Effect name="left" tool={sink} input={0} />
          <NeverReady />
        </ScopePath>
      </Suspense>
      <Suspense fallback={null}>
        <ScopePath segment={{ name: "B" }}>
          <Right />
        </ScopePath>
      </Suspense>
    </>,
  );
  await settle(root, 100);
  assertEquals(host.keys("propose"), ["B/right#0"], "on first mount the ready sibling commits alone");

  addRight(2);
  await settle(root, 100);
  assertEquals(host.keys("propose"), ["B/right#0", "B/right#1"], "an update to the ready sibling commits");
  assertEquals(host.holds(), []);
  root.unmount();
  await root.idle();
});

Deno.test("a committed boundary that suspends forever does not block a new effect in its sibling", async () => {
  const { host, root } = setup();
  const never = new Promise<string>(() => {});
  let suspendLeft!: (s: boolean) => void;
  let addRight!: (n: number) => void;
  function Left() {
    const [suspended, set] = useState(false);
    suspendLeft = set;
    if (suspended) use(never);
    return <Effect name="left" tool={sink} input={0} />;
  }
  function Right() {
    const [n, set] = useState(1);
    addRight = set;
    return (
      <>{Array.from({ length: n }, (_, i) => <Effect key={i} name="right" id={i} tool={sink} input={i} />)}</>
    );
  }
  root.render(
    <>
      <Suspense fallback={null}>
        <Left />
      </Suspense>
      <Suspense fallback={null}>
        <Right />
      </Suspense>
    </>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["left", "right#0"]);

  suspendLeft(true);
  await settle(root, 100);
  addRight(2);
  await settle(root, 100);
  assertEquals(host.keys("propose"), ["left", "right#0", "right#1"]);
  assertEquals(host.holds(), [], "the hidden sibling is not held");
  assertEquals(committedEffects(root).find((e) => e.current.key.at(-1)?.name === "left")?.hidden, true);
  root.unmount();
  await root.idle();
});

// Props changes and host failures.
Deno.test("a changed input under the same key is proposed again and the conflict is recorded", async () => {
  const host = new FakeHost();
  const seen: string[] = [];
  const caught: unknown[] = [];
  const root = createRoot(host, "bead-1", 1, {
    onIssue: (issue) => seen.push(issue.kind),
    onCaughtError: (error) => caught.push(error),
  });
  let setInput!: (n: number) => void;
  function App() {
    const [input, set] = useState(1);
    setInput = set;
    return <Effect name="send" tool={sink} input={{ n: input }} />;
  }
  root.render(
    <Boundary>
      <App />
    </Boundary>,
  );
  await settle(root);
  setInput(1);
  await settle(root);
  assertEquals(host.keys("propose"), ["send"], "an equal input is not a change");

  setInput(2);
  await settle(root);
  assertEquals(host.keys("propose"), ["send", "send"]);
  assertEquals(root.issues.length, 1);
  const issue = root.issues[0];
  assert(issue.kind === "conflict");
  assertEquals(issue.key, [{ name: "bead-1" }, { name: "send" }]);
  assert("recorded" in issue.result);
  assertEquals(issue.result.recorded.inputHash, '{"n":1}');
  assertEquals(seen, ["conflict"]);
  assertEquals(caught.length, 1);
  assert(caught[0] instanceof EffectConflict);
  root.unmount();
  await root.idle();
});

Deno.test("a host call that rejects is recorded, and the commit is not affected", async () => {
  const { host, root } = setup(false);
  host.failNext("propose");
  root.render(
    <>
      <Effect name="first" tool={sink} input={1} />
      <Effect name="second" tool={sink} input={2} />
    </>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["first", "second"]);
  assertEquals(committedEffects(root).length, 2);
  assertEquals(root.issues, [{
    kind: "failed",
    method: "propose",
    key: [{ name: "bead-1" }, { name: "first" }],
    code: "unavailable",
    message: "injected failure",
  }]);
  root.unmount();
  await root.idle();
});

Deno.test("a malformed effect throws at render, into the nearest boundary, and issues nothing", async () => {
  const { host, root } = setup();
  const caught: unknown[] = [];
  class Catch extends Boundary {
    override componentDidCatch(error: unknown) {
      caught.push(error);
    }
  }
  root.render(
    <Catch>
      <Effect name="$reserved" tool={sink} input={1} />
    </Catch>,
  );
  await settle(root);
  assertEquals(host.calls, []);
  assertEquals(caught.length, 1);
  root.unmount();
});
