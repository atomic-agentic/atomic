// Waiting stays local: a scope suspended on a long wait delays no commit outside it, in its own bead
// or in another one, and a scope that suspends again after it committed is hidden, not removed.
//
// These tests run on React's real scheduler, so they wait for it with `settle` rather than `act`.

import { assert, assertEquals } from "@std/assert";
import { type ReactNode, use, useState } from "react";
import type { Json, ToolRef } from "../host.ts";
import { Effect } from "./elements.tsx";
import type { RequestInstance } from "./host_config.ts";
import { type AtomalRoot, createRoot } from "./root.ts";
import { settleKey } from "./runtime.ts";
import { Scope } from "./scope.tsx";
import { FakeHost } from "./testing/fake_host.ts";

const sink: ToolRef = { name: "sink", binding: { channel: "test" } };

const tick = (ms = 0) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function settle(roots: AtomalRoot[], ms = 60): Promise<void> {
  await tick(ms);
  for (const root of roots) await root.idle();
  await tick(10);
}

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

// The acceptance test.
Deno.test("with one scope suspended on a long wait, a sibling scope and a second bead both commit", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const never = new Promise<string>(() => {});
  let sleeperPassed = false;
  function LongWait(): ReactNode {
    use(never); // A ten-minute sleep or a long test run, as far as React can tell.
    sleeperPassed = true;
    return <Effect name="after-wait" tool={sink} input={0} />;
  }
  const doneA: Json[] = [];
  const beadA = createRoot(host, "bead-a", 1, { onUncaughtError: (e) => uncaught.push(e) });
  const beadB = createRoot(host, "bead-b", 1, { onUncaughtError: (e) => uncaught.push(e) });
  beadA.render(
    <>
      <Scope name="sleeper">
        <Effect name="before-wait" tool={sink} input={0} />
        <LongWait />
      </Scope>
      <Scope name="worker" onDone={(o) => doneA.push(o)}>
        <Effect name="send" tool={sink} input={1} />
      </Scope>
    </>,
  );
  beadB.render(
    <Scope name="review">
      <Effect name="post" tool={sink} input={2} />
    </Scope>,
  );
  await settle([beadA, beadB], 100);

  const proposed = host.requests("propose").map((r) =>
    `${r.journal}:${r.key.slice(1).map((s) => s.name).join("/")}`
  );
  assertEquals(proposed.sort(), ["bead-a:worker/send", "bead-b:review/post"]);
  assertEquals(sleeperPassed, false, "the sleeping scope is still waiting");

  // The sibling settles while the sleeper still waits.
  await beadA.store.append([{
    key: settleKey([{ name: "bead-a" }, { name: "worker" }]),
    kind: "settle",
    payload: { status: "done", output: "sent" },
  }]);
  await settle([beadA, beadB]);
  assertEquals(doneA, ["sent"]);
  assertEquals(sleeperPassed, false);
  assertEquals(host.holds(), []);
  assertEquals(uncaught, []);
  beadA.unmount();
  beadB.unmount();
  await settle([beadA, beadB], 0);
});

Deno.test("a scope that suspends again after it committed is hidden, not removed, and its nested scope comes back", async () => {
  const host = new FakeHost();
  const uncaught: unknown[] = [];
  const later = Promise.withResolvers<string>();
  let wait!: (w: boolean) => void;
  function MaybeWait(): ReactNode {
    const [waiting, set] = useState(false);
    wait = set;
    if (waiting) use(later.promise);
    return null;
  }
  const root = createRoot(host, "j", 1, { onUncaughtError: (e) => uncaught.push(e) });
  root.render(
    <>
      <Scope name="tests">
        <Effect name="mark" tool={sink} input={0} />
        <Scope name="nested">
          <Effect name="inner" tool={sink} input={1} />
        </Scope>
        <MaybeWait />
      </Scope>
      <Scope name="other">
        <Effect name="send" tool={sink} input={2} />
      </Scope>
    </>,
  );
  await settle([root]);
  assertEquals(host.keys("propose").sort(), ["other/send", "tests/mark", "tests/nested/inner"]);
  const mark = committedEffects(root).find((e) => e.current.key.at(-1)!.name === "mark")!;
  const inner = committedEffects(root).find((e) => e.current.key.at(-1)!.name === "inner")!;

  wait(true);
  await settle([root], 100);
  assertEquals(mark.hidden, true, "the scope's committed content is hidden");
  assert(committedEffects(root).includes(inner), "and stays in the committed tree");
  assertEquals(host.holds(), [], "hiding holds nothing");
  assertEquals(host.stage(mark.current.key), "proposed");

  later.resolve("passed");
  await settle([root], 400);
  assertEquals(mark.hidden, false);
  assertEquals(host.keys("propose").length, 3, "revealing proposes nothing");
  assertEquals(host.holds(), []);
  assertEquals(uncaught, [], "the nested scope registers again on reveal without a duplicate");
  assertEquals(host.journalEntries("j").filter((e) => e.kind === "error"), []);
  root.unmount();
  await root.idle();
});
