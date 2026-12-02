// Scopes, the journaled error boundary and the containers: what each records, what each reads back,
// and what a recovered tree renders.
//
// These tests run on React's real scheduler, so they wait for it with `settle` rather than `act`.
// Settlements are appended straight to the store (or by `Settler`, which does the same from an
// effect), standing in for `<Result>`.

import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { type ReactNode, useEffect, useState } from "react";
import type { AppendRequest, ErrorPayload, JournalEntry, Json, Key, ToolRef } from "../host.ts";
import { Effect, Result } from "./elements.tsx";
import { ErrorBoundary } from "./error_boundary.tsx";
import type { RequestInstance } from "./host_config.ts";
import { type AtomalRoot, createRoot, openRoot, type RootOptions } from "./root.ts";
import { currentRuntime, currentScope, type Deliver, settleKey } from "./runtime.ts";
import { Parallel, Sequence } from "./containers.tsx";
import { Scope } from "./scope.tsx";
import { useAgentState } from "./state.ts";
import { FakeHost, keyName } from "./testing/fake_host.ts";

const sink: ToolRef = { name: "sink", binding: { channel: "test" } };

const tick = (ms = 0) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Lets React's scheduler run, then waits for every host call to settle. */
async function settle(root: AtomalRoot, ms = 60): Promise<void> {
  await tick(ms);
  await root.idle();
  await tick(10);
}

/** A key in journal "j" from scope names. */
function k(...names: string[]): Key {
  return [{ name: "j" }, ...names.map((name) => ({ name }))];
}

function entries(host: FakeHost, kind: string): JournalEntry[] {
  return host.journalEntries("j").filter((e) => e.kind === kind);
}

function keysOf(host: FakeHost, kind: string): string[] {
  return entries(host, kind).map((e) => keyName(e.key));
}

/** Every effect instance in the committed tree, in order. */
function committedEffects(root: AtomalRoot): RequestInstance[] {
  const out: RequestInstance[] = [];
  const walk = (children: readonly unknown[]) => {
    for (const child of children as { kind: string; children?: unknown[] }[]) {
      if (child.kind === "request") out.push(child as RequestInstance);
      else if (child.children) walk(child.children);
    }
  };
  walk(root.container.children);
  return out;
}

/**
 * A delivery function shared by every root a test opens, standing in for the real one: it runs a
 * callback once per entry across roots, and records every call it was asked to make.
 */
function sharedDelivery(): { asked: number[]; deliver: RootOptions["deliver"] } {
  const asked: number[] = [];
  const ran = new Set<number>();
  const deliver: Deliver = async (entry, callback) => {
    asked.push(entry.seq);
    if (ran.has(entry.seq)) return;
    ran.add(entry.seq);
    callback();
  };
  return { asked, deliver: () => deliver };
}

function options(uncaught: unknown[], extra: RootOptions = {}): RootOptions {
  return { onUncaughtError: (error) => uncaught.push(error), ...extra };
}

/** Stands in for `<Result value>`: settles the enclosing scope from the commit phase. */
function Settler({ value }: { value: Json }): ReactNode {
  const runtime = currentRuntime();
  const scope = currentScope();
  useEffect(() => {
    runtime.store.append([{
      key: settleKey(scope),
      kind: "settle",
      payload: { status: "done", output: value },
    }]);
  }, []);
  return null;
}

async function settleScope(root: AtomalRoot, scope: Key, output: Json): Promise<void> {
  await root.store.append([{ key: settleKey(scope), kind: "settle", payload: { status: "done", output } }]);
}

// ---------------------------------------------------------------------------------------------------
// ErrorBoundary

Deno.test("an error boundary records its error once, delivers onError once, and recovery renders the fallback without the thrower", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const delivery = sharedDelivery();
  const errors: ErrorPayload[] = [];
  let throws = 0;
  function Thrower(): ReactNode {
    throws++;
    throw new Error("boom");
  }
  const tree = (
    <ErrorBoundary
      onError={(e) => errors.push(e)}
      fallback={(e) => <Effect name="report" tool={sink} input={e.message} />}
    >
      <Effect name="sibling" tool={sink} input={1} />
      <Thrower />
    </ErrorBoundary>
  );
  const root = createRoot(host, "j", 1, options(uncaught, { deliver: delivery.deliver }));
  root.render(tree);
  await settle(root);
  assert(throws >= 1);
  const recorded = entries(host, "error");
  assertEquals(recorded.map((e) => [keyName(e.key), e.payload]), [["$error", {
    name: "Error",
    message: "boom",
  }]]);
  assertEquals(errors, [{ name: "Error", message: "boom" }]);
  assertEquals(host.keys("propose"), ["report"], "the fallback commits; the thrower's sibling never does");

  root.render(tree);
  await settle(root);
  assertEquals(entries(host, "error").length, 1);
  assertEquals(errors.length, 1, "a re-render delivers nothing again");
  root.unmount();
  await root.idle();

  // Recovery: a new root over the same journal.
  throws = 0;
  const proposalsBefore = host.keys("propose").length;
  const recovered = await openRoot(host, "j", 1, options(uncaught, { deliver: delivery.deliver }));
  recovered.render(tree);
  await settle(recovered);
  assertEquals(throws, 0, "the failed subtree is not rendered again");
  assertEquals(entries(host, "error").length, 1);
  assertEquals(host.keys("propose").slice(proposalsBefore), ["report"]);
  assert(
    delivery.asked.every((seq) => seq === recorded[0].seq),
    "onError is delivered against the error entry",
  );
  assertEquals(errors.length, 1);
  assertEquals(uncaught, []);
  recovered.unmount();
  await recovered.idle();
});

Deno.test("a boundary with neither onError nor fallback records the error and passes it to the next boundary up", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const delivery = sharedDelivery();
  const errors: ErrorPayload[] = [];
  let throws = 0;
  let inside = 0;
  function Thrower(): ReactNode {
    throws++;
    throw new TypeError("bad input");
  }
  function Inside(): ReactNode {
    inside++;
    return null;
  }
  const tree = (
    <ErrorBoundary onError={(e) => errors.push(e)}>
      <Scope name="task">
        <Inside />
        <ErrorBoundary id="inner">
          <Thrower />
        </ErrorBoundary>
      </Scope>
    </ErrorBoundary>
  );
  const root = createRoot(host, "j", 1, options(uncaught, { deliver: delivery.deliver }));
  root.render(tree);
  await settle(root, 100);
  const payload = { name: "TypeError", message: "bad input" };
  assertEquals(
    entries(host, "error").map((e) => [keyName(e.key), e.payload]),
    [["task/$error#inner", payload], ["task/$error", payload], ["$error", payload]],
    "each boundary on the way records the same error, innermost first",
  );
  assertEquals(errors, [payload]);
  root.unmount();
  await root.idle();

  throws = 0;
  inside = 0;
  const recovered = await openRoot(host, "j", 1, options(uncaught, { deliver: delivery.deliver }));
  recovered.render(tree);
  await settle(recovered);
  assertEquals(
    [throws, inside],
    [0, 0],
    "the outer boundary's entry is found first; the scope is never rendered",
  );
  assertEquals(entries(host, "error").length, 3);
  assertEquals(errors, [payload]);
  assertEquals(uncaught, []);
  recovered.unmount();
  await recovered.idle();
});

Deno.test("two boundaries in one scope are refused unless the second takes an id", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const errors: ErrorPayload[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <ErrorBoundary onError={(e) => errors.push(e)}>
      <Scope name="s">
        <ErrorBoundary fallback={null}>
          <Effect name="send" tool={sink} input={1} />
        </ErrorBoundary>
      </Scope>
    </ErrorBoundary>,
  );
  await settle(root, 100);
  assertEquals(errors.map((e) => e.name), ["DuplicateKey"]);
  assertEquals(keysOf(host, "error"), ["s/$error", "$error"]);
  assertEquals(host.keys("propose"), []);
  root.unmount();
  await root.idle();
});

// ---------------------------------------------------------------------------------------------------
// <Scope>

Deno.test("a scope settles from its settle entry, delivers onDone once, and then hides its content without holding it", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const outputs: Json[] = [];
  let renders = 0;
  function Content(): ReactNode {
    renders++;
    return <Effect name="send" tool={sink} input="x" />;
  }
  const tree = (
    <Scope name="work" onDone={(o) => outputs.push(o)}>
      <Content />
    </Scope>
  );
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(tree);
  await settle(root);
  assertEquals(host.keys("propose"), ["work/send"]);
  const [send] = committedEffects(root);
  const before = renders;

  await settleScope(root, k("work"), { n: 1 });
  await settle(root);
  assertEquals(outputs, [{ n: 1 }]);
  assertEquals(send.hidden, true, "a settled scope's content is hidden");
  assertEquals(committedEffects(root), [send], "and stays in the committed tree");
  assertEquals(host.holds(), []);
  assertEquals(renders, before, "nothing in a settled scope renders again");

  root.render(tree);
  await settle(root);
  assertEquals(outputs, [{ n: 1 }], "a re-render delivers nothing again");
  assertEquals(keysOf(host, "settle"), ["work/$settle"]);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
  assertEquals(keysOf(host, "admission"), [], "root teardown does not retire a settled scope");
  const recovered = await openRoot(host, "j", 1, options(uncaught));
  recovered.render(tree);
  await settle(recovered);
  assertEquals(renders, before, "the recovered scope stays hidden");
  assertEquals(outputs, [{ n: 1 }], "the recovered scope does not deliver its callback twice");
  assertEquals(uncaught, []);
  recovered.unmount();
  await recovered.idle();
});

Deno.test("a scope removed by an application commit retires even if the root then stops", async () => {
  const host = new FakeHost();
  const root = createRoot(host, "j", 1);
  root.render(
    <Scope name="work" onDone={() => {}}>
      <Result value="done" />
    </Scope>,
  );
  await settle(root);
  const removed = Promise.withResolvers<void>();
  root.render(null, removed.resolve);
  await removed.promise;
  root.unmount();
  await root.idle();
  assertEquals(keysOf(host, "admission"), ["work/$retired"]);
});

Deno.test("an old epoch cannot retire a scope after the new claimant takes over", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  const tree = (
    <Scope name="work" onDone={() => {}}>
      <Result value="done" />
    </Scope>
  );
  root.render(tree);
  await settle(root);
  assertEquals(keysOf(host, "settle"), ["work/$settle"]);

  host.setEpoch("j", 2);
  root.render(null);
  await settle(root);
  assertEquals(keysOf(host, "admission"), []);
  const [issue] = root.issues;
  assert(issue?.kind === "failed");
  assertEquals([issue.method, issue.key, issue.code], ["append", k("work", "$retired"), "stale-epoch"]);
  root.unmount();
  await root.idle();

  const recovered = await openRoot(host, "j", 2, options(uncaught));
  recovered.render(tree);
  await settle(recovered);
  assertEquals(uncaught, []);
  assertEquals(keysOf(host, "settle"), ["work/$settle"]);
  recovered.unmount();
  await recovered.idle();
});

Deno.test("a scope without onDone passes its result up to the enclosing scope, up to the journal itself", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const outputs: Json[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <>
      <Scope name="a" onDone={(o) => outputs.push(o)}>
        <Scope name="inner">
          <Settler value="from-inner" />
        </Scope>
      </Scope>
      <Scope name="solo">
        <Settler value="from-solo" />
      </Scope>
    </>,
  );
  await settle(root, 100);
  assertEquals(outputs, ["from-inner"]);
  const settled = Object.fromEntries(entries(host, "settle").map((e) => [keyName(e.key), e.payload]));
  assertEquals(settled, {
    "a/inner/$settle": { status: "done", output: "from-inner" },
    "a/$settle": { status: "done", output: "from-inner" },
    "solo/$settle": { status: "done", output: "from-solo" },
    "$settle": { status: "done", output: "from-solo" },
  });
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

Deno.test("a recovered scope passes its result up only while the parent needs a settlement", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const result = { status: "done", output: "recorded repair", commit: "repair-commit" };
  const parent = settleKey(k());
  host.hostAppend("j", { key: settleKey(k("repair")), kind: "settle", payload: result });

  host.setEpoch("j", 2);
  const recovered = await openRoot(host, "j", 2, options(uncaught));
  recovered.render(<Scope name="repair" />);
  await settle(recovered);
  assertEquals(host.requests("append"), [{
    journal: "j",
    epoch: 2,
    entries: [{ key: parent, kind: "settle", payload: result }],
  }]);
  assertEquals(recovered.store.first(parent, "settle")?.payload, result);
  recovered.unmount();
  await recovered.idle();

  host.setEpoch("j", 3);
  const before = host.calls.length;
  const replay = await openRoot(host, "j", 3, options(uncaught));
  replay.render(<Scope name="repair" />);
  await settle(replay);
  assertEquals(replay.store.first(parent, "settle")?.payload, result);
  replay.unmount();
  await replay.idle();
  assertEquals(host.calls.slice(before).map(({ method }) => method), ["fold"]);
  assertEquals(uncaught, []);
  assertEquals(replay.store.errors, []);
});

// ---------------------------------------------------------------------------------------------------
// <Sequence>

const renders = new Map<string, number>();

function Phase(
  { label }: { label: string; onDone?: (o: Json) => void; onError?: (e: ErrorPayload) => void },
) {
  renders.set(label, (renders.get(label) ?? 0) + 1);
  return <Effect name="work" tool={sink} input={label} />;
}

Deno.test("a sequence starts each child when the one before settles, and settles with the last child's output", async () => {
  renders.clear();
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const childDone: Json[] = [];
  const done: Json[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <Sequence name="pkg" onDone={(o) => done.push(o)}>
      <Phase key="migrate" label="migrate" onDone={(o) => childDone.push(o)} />
      <Phase key="check" label="check" />
      <Phase key="merge" label="merge" />
    </Sequence>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["pkg/migrate/work"]);
  assertEquals(renders.has("check"), false);

  await settleScope(root, k("pkg", "migrate"), "migrated");
  await settle(root);
  assertEquals(host.keys("propose"), ["pkg/migrate/work", "pkg/check/work"]);
  assertEquals(childDone, ["migrated"], "the child element's onDone is delivered");
  assertEquals(host.holds(), [], "the settled child is hidden, not removed");

  await settleScope(root, k("pkg", "check"), "checked");
  await settle(root);
  assertEquals(host.keys("propose"), ["pkg/migrate/work", "pkg/check/work", "pkg/merge/work"]);
  assertEquals(done, []);

  await settleScope(root, k("pkg", "merge"), "merged");
  await settle(root);
  assertEquals(done, ["merged"]);
  const settled = entries(host, "settle").map((
    e,
  ) => [keyName(e.key), (e.payload as { output: Json }).output]);
  assertEquals(settled, [
    ["pkg/migrate/$settle", "migrated"],
    ["pkg/check/$settle", "checked"],
    ["pkg/merge/$settle", "merged"],
    ["pkg/$settle", "merged"],
  ], "a sequence with an onDone does not pass its result further up");
  assertEquals(childDone, ["migrated"]);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

Deno.test("a sequence's second child first renders with the state from the first child's delivery", async () => {
  const pending: string[] = [];
  const firstDelivery = Promise.withResolvers<void>();
  const secondDelivery = Promise.withResolvers<void>();
  class SlowDeliveryHost extends FakeHost {
    override async append(req: AppendRequest) {
      const delivery = req.entries.find((entry) => entry.kind === "delivery");
      if (delivery !== undefined) {
        const child = delivery.key.at(-2)!.name;
        pending.push(child);
        await (child === "first" ? firstDelivery.promise : secondDelivery.promise);
      }
      return super.append(req);
    }
  }
  const host = new SlowDeliveryHost();
  const uncaught: unknown[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  const seen: number[] = [];
  function First(_props: { onDone?: (output: Json) => void }) {
    return <Result value={42} />;
  }
  function Second({ value }: { value: number; onDone?: () => void }) {
    seen.push(value);
    return <Result value={value} />;
  }
  function Agent() {
    const [value, setValue] = useAgentState<number>("value", 0);
    return (
      <Sequence>
        <First key="first" onDone={(output) => setValue(output as number)} />
        <Second key="second" value={value} onDone={() => {}} />
      </Sequence>
    );
  }
  try {
    root.render(<Agent />);
    await settle(root);
    assertEquals(seen, [], "the second child must wait while the first delivery is in flight");
    assertEquals(pending, ["first"], "the first child's delivery append must be in flight");
    firstDelivery.resolve();
    await settle(root);
    assertEquals(seen[0], 42, "the first render already sees the callback's state");
    assertEquals(pending, ["first", "second"]);
    assertEquals(
      keysOf(host, "settle"),
      ["first/$settle", "second/$settle"],
      "the sequence must wait for the final child's delivery before settling",
    );
    secondDelivery.resolve();
    await settle(root);
    assertEquals(keysOf(host, "settle"), ["first/$settle", "second/$settle", "$settle"]);
    assertEquals(entries(host, "settle").at(-1)?.payload, { status: "done", output: 42 });
    assertEquals(uncaught, []);
  } finally {
    firstDelivery.resolve();
    secondDelivery.resolve();
    root.unmount();
    await root.idle();
  }
});

Deno.test("a recovered sequence starts at the first child with no settlement and never renders the settled ones", async () => {
  renders.clear();
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  host.hostAppend("j", {
    key: settleKey(k("pkg", "migrate")),
    kind: "settle",
    payload: { status: "done", output: "migrated" },
  });
  const done: Json[] = [];
  const root = await openRoot(host, "j", 1, options(uncaught));
  // An unnamed sequence lives in the enclosing scope and settles it.
  root.render(
    <Scope name="pkg" onDone={(o) => done.push(o)}>
      <Sequence>
        <Phase key="migrate" label="migrate" />
        <Phase key="check" label="check" />
      </Sequence>
    </Scope>,
  );
  await settle(root);
  assertEquals(renders.get("migrate"), undefined, "child 1's work is not rendered again");
  assertEquals(host.keys("propose"), ["pkg/check/work"]);

  await settleScope(root, k("pkg", "check"), "checked");
  await settle(root);
  assertEquals(done, ["checked"]);
  assertEquals(keysOf(host, "settle"), ["pkg/migrate/$settle", "pkg/check/$settle", "pkg/$settle"]);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

// ---------------------------------------------------------------------------------------------------
// <Parallel>

Deno.test("a parallel with limit 2 admits two of four, the third when one settles, and recovers its admissions from the journal", async () => {
  renders.clear();
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const outs: Json[] = [];
  const tree = (
    <Parallel name="coders" limit={2}>
      {["a", "b", "c", "d"].map((key) => <Phase key={key} label={key} onDone={(o) => outs.push([key, o])} />)}
    </Parallel>
  );
  const delivery = sharedDelivery();
  const root = createRoot(host, "j", 1, options(uncaught, { deliver: delivery.deliver }));
  root.render(tree);
  await settle(root);
  assertEquals(keysOf(host, "admission"), ["coders/$admit#a", "coders/$admit#b"]);
  assertEquals(entries(host, "admission").map((e) => e.payload), [{ child: "a" }, { child: "b" }]);
  assertEquals(host.keys("propose"), ["coders/a/work", "coders/b/work"]);

  await settleScope(root, k("coders", "a"), "fixed-a");
  await settle(root);
  assertEquals(keysOf(host, "admission"), ["coders/$admit#a", "coders/$admit#b", "coders/$admit#c"]);
  assertEquals(host.keys("propose"), ["coders/a/work", "coders/b/work", "coders/c/work"]);
  assertEquals(outs, [["a", "fixed-a"]]);
  assertEquals(host.holds(), [], "the settled child stays admitted and mounted");
  root.unmount();
  await root.idle();

  // Recovery: the admitted children render at once, the settled one hidden, and nothing is admitted again.
  renders.clear();
  const proposalsBefore = host.keys("propose").length;
  const recovered = await openRoot(host, "j", 1, options(uncaught, { deliver: delivery.deliver }));
  recovered.render(tree);
  await settle(recovered);
  const settledA = entries(host, "settle")[0].seq;
  assert(
    delivery.asked.filter((seq) => seq === settledA).length >= 2,
    "a's onDone is asked again against its entry",
  );
  assertEquals([renders.get("a"), renders.has("b"), renders.has("c"), renders.get("d")], [
    undefined,
    true,
    true,
    undefined,
  ]);
  assertEquals(host.keys("propose").slice(proposalsBefore), ["coders/b/work", "coders/c/work"]);
  assertEquals(entries(host, "admission").length, 3);

  await settleScope(recovered, k("coders", "b"), "fixed-b");
  await settle(recovered);
  assertEquals(keysOf(host, "admission").at(-1), "coders/$admit#d");
  assertEquals(host.keys("propose").slice(proposalsBefore), [
    "coders/b/work",
    "coders/c/work",
    "coders/d/work",
  ]);
  assertEquals(outs, [["a", "fixed-a"], ["b", "fixed-b"]]);
  assertEquals(uncaught, []);
  recovered.unmount();
  await recovered.idle();
});

Deno.test("a parallel child whose error goes to its onError frees its place", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const failed: string[] = [];
  function Fails(_: { onError?: (e: ErrorPayload) => void }): ReactNode {
    throw new Error("verification failed");
  }
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <Parallel limit={1}>
      <Fails key="first" onError={(e) => failed.push(e.message)} />
      <Phase key="second" label="second" />
    </Parallel>,
  );
  await settle(root, 100);
  assertEquals(failed, ["verification failed"]);
  assertEquals(keysOf(host, "error"), ["first/$error"]);
  assertEquals(keysOf(host, "admission"), ["$admit#first", "$admit#second"]);
  assertEquals(host.keys("propose"), ["second/work"]);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

// ---------------------------------------------------------------------------------------------------
// Duplicates

Deno.test("two scopes with the same name under one parent fail at run time and issue nothing under the shared key", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const errors: ErrorPayload[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <ErrorBoundary onError={(e) => errors.push(e)}>
      <Scope name="coder">
        <Effect name="one" tool={sink} input={1} />
      </Scope>
      <Scope name="coder">
        <Effect name="two" tool={sink} input={2} />
      </Scope>
    </ErrorBoundary>,
  );
  await settle(root, 100);
  assertEquals(errors.map((e) => e.name), ["DuplicateKey"]);
  assertStringIncludes(errors[0].message, "two scopes with the key j/coder");
  assertEquals(host.keys("propose"), []);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

Deno.test("a retried scope must carry a new attempt: without one it is refused, with one it is new work", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const errors: ErrorPayload[] = [];
  let control!: { setPhase: (p: string) => void; setAttempt: (n: number) => void };
  function Triage({ attempt }: { attempt: number }): ReactNode {
    return (
      <>
        <Effect name="send" tool={sink} input={attempt} />
        <Settler value={attempt} />
      </>
    );
  }
  function Phases(): ReactNode {
    const [phase, setPhase] = useState("work");
    const [attempt, setAttempt] = useState(1);
    control = { setPhase, setAttempt };
    if (phase !== "work") return null;
    return (
      <Scope name="triage" attempt={attempt} onDone={() => setPhase("rest")}>
        <Triage attempt={attempt} />
      </Scope>
    );
  }
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <ErrorBoundary onError={(e) => errors.push(e)}>
      <Phases />
    </ErrorBoundary>,
  );
  await settle(root, 100);
  assertEquals(host.keys("propose"), ["triage@1/send"]);
  assertEquals(keysOf(host, "settle"), ["triage@1/$settle"]);

  // A retry with a new attempt is a new scope: its content renders, and it settles under its own key.
  control.setAttempt(2);
  control.setPhase("work");
  await settle(root, 100);
  assertEquals(host.keys("propose"), ["triage@1/send", "triage@2/send"]);
  assertEquals(keysOf(host, "settle"), ["triage@1/$settle", "triage@2/$settle"]);
  assertEquals(errors, []);

  // The same key again would find the old settlement and do nothing; it is refused instead.
  control.setPhase("work");
  await settle(root, 100);
  assertEquals(errors.map((e) => e.name), ["DuplicateKey"]);
  assertStringIncludes(errors[0].message, "a retry needs a new attempt");
  assertEquals(host.keys("propose"), ["triage@1/send", "triage@2/send"]);
  assertEquals(keysOf(host, "settle"), ["triage@1/$settle", "triage@2/$settle"]);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

Deno.test("container children without keys, or with one key twice, fail at run time and admit or issue nothing", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const errors: ErrorPayload[] = [];
  const root = createRoot(host, "j", 1, options(uncaught));
  root.render(
    <>
      <Scope name="a" onError={(e) => errors.push(e)}>
        <Sequence>
          <Phase label="first" />
          <Phase label="second" />
        </Sequence>
      </Scope>
      <Scope name="b" onError={(e) => errors.push(e)}>
        <Parallel limit={2}>
          <Phase key="same" label="one" />
          <Phase key="same" label="two" />
        </Parallel>
      </Scope>
      <Scope name="c" onError={(e) => errors.push(e)}>
        <Parallel>
          <Phase key="x" label="x" />
        </Parallel>
        <Sequence>
          <Phase key="y" label="y" />
        </Sequence>
      </Scope>
    </>,
  );
  await settle(root, 100);
  assertEquals(errors.map((e) => e.name), ["DuplicateKey", "DuplicateKey", "DuplicateKey"]);
  assertStringIncludes(errors[0].message, "has no key");
  assertStringIncludes(errors[1].message, `have the key "same"`);
  assertStringIncludes(errors[2].message, "two containers with the key j/c");
  assertEquals(keysOf(host, "error").sort(), ["a/$error", "b/$error", "c/$error"]);
  assertEquals(entries(host, "admission").length, 0);
  assertEquals(host.keys("propose"), []);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});

Deno.test("StrictMode's double render and double mount register each scope once and issue each request once", async () => {
  renders.clear();
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const errors: ErrorPayload[] = [];
  const done: Json[] = [];
  const root = createRoot(host, "j", 1, options(uncaught, { strict: true }));
  root.render(
    <ErrorBoundary onError={(e) => errors.push(e)}>
      <Scope name="outer" onDone={(o) => done.push(o)}>
        <Sequence>
          <Phase key="first" label="first" />
          <Parallel key="fan" limit={1}>
            <Phase key="p" label="p" />
            <Phase key="q" label="q" />
          </Parallel>
        </Sequence>
      </Scope>
    </ErrorBoundary>,
  );
  await settle(root);
  assertEquals(host.keys("propose"), ["outer/first/work"]);
  await settleScope(root, k("outer", "first"), 1);
  await settle(root, 100);
  assertEquals(host.keys("propose"), ["outer/first/work", "outer/fan/p/work"]);
  assertEquals(keysOf(host, "admission"), ["outer/fan/$admit#p"]);
  assertEquals(errors, []);
  assertEquals(uncaught, []);
  root.unmount();
  await root.idle();
});
