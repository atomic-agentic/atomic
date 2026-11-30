import { assert, assertEquals } from "@std/assert";
import { createElement, useLayoutEffect } from "react";
import { assertAgentsLint, assertNoSuppressions } from "../lint/lint_agents.ts";
import type { JournalEntry } from "../src/host.ts";
import { openReferenceHost } from "../src/refhost/sqlite_host.ts";
import { type ChaosRun, journalShape, runChaos } from "../src/renderer/chaos.tsx";
import { openRoot } from "../src/renderer/root.ts";
import { settleKey } from "../src/renderer/runtime.ts";
import { Smoke } from "./agents/smoke.tsx";
import { spike } from "./harness.ts";

const projectDir = new URL("../", import.meta.url);

async function agentFiles(directory: string): Promise<string[]> {
  const files: string[] = [];
  for await (const entry of Deno.readDir(new URL(`${directory}/`, projectDir))) {
    const path = `${directory}/${entry.name}`;
    if (entry.isDirectory) {
      files.push(...await agentFiles(path));
    } else if (entry.isFile && /\.(?:[cm]?[jt]s|[jt]sx)$/.test(entry.name)) {
      files.push(path);
    }
  }
  return files;
}

async function examples(): Promise<string[]> {
  try {
    await Deno.stat(new URL("examples", projectDir));
  } catch (error) {
    if (error instanceof Deno.errors.NotFound) return [];
    throw error;
  }
  return await agentFiles("examples");
}

spike(10, "all available agent files pass lint with no suppressions", async () => {
  const spikeFiles = (await agentFiles("spike/agents")).filter((path) =>
    !path.split("/").at(-1)!.startsWith("lint_")
  );
  assert(spikeFiles.length > 0, "expected at least one spike agent");
  const paths = [...spikeFiles, ...await examples()].sort();
  for (const path of paths) {
    assertNoSuppressions(path, await Deno.readTextFile(new URL(path, projectDir)));
  }
  await assertAgentsLint(paths);
});

const journal = "ergonomics";
const now = 1_000;
const chaosMs = 2_500; // Allow successive Suspense reveals and the remount on a busy scheduler.

async function smokeRun(recordedRead?: JournalEntry): Promise<ChaosRun & { initialRenders: number }> {
  const dir = await Deno.makeTempDir({ prefix: "atomal-ergonomics-" });
  let initialRenders = 0;
  let committed = false;
  function ObservedSmoke() {
    if (!committed) initialRenders++;
    useLayoutEffect(() => {
      committed = true;
    }, []);
    return createElement(Smoke, { pauseMs: 0 });
  }
  const element = createElement(ObservedSmoke);
  try {
    // The host clock gives the timer the same recorded deadline in both runs.
    const host = openReferenceHost({ path: `${dir}/host.sqlite`, now: () => now });
    try {
      await host.createBead({ journal, effects: {} });
      const claim = await host.claim({ journal, worker: "ergonomics-test", ttlMs: 2_000 });
      assert(claim.status === "held");
      const { epoch } = claim;
      if (recordedRead !== undefined) {
        // Chaos injects suspensions only when replaying reads. Seed just the first read from the
        // live run. Smoke still sets the timer, reads its second value and settles under chaos.
        const { key, kind, payload } = recordedRead;
        assert(kind === "read");
        await host.append({ journal, epoch, entries: [{ key, kind, payload }] });
        const result = await runChaos({
          host,
          journal,
          epoch,
          element,
          settleMs: chaosMs,
          seed: 1,
          suspendRate: 1,
          remounts: 1,
          remountEveryMs: 35,
        });
        return { ...result, initialRenders };
      }

      const errors: unknown[] = [];
      const root = await openRoot(host, journal, epoch, {
        watchMs: 10,
        onUncaughtError: (error) => errors.push(error),
      });
      const key = settleKey([{ name: journal }]);
      try {
        root.render(element);
        const deadline = performance.now() + 5_000;
        while (
          !root.store.first(key, "settle") && errors.length === 0 && root.store.errors.length === 0 &&
          performance.now() < deadline
        ) {
          await new Promise((resolve) => setTimeout(resolve, 10));
        }
        await root.idle();
      } finally {
        root.unmount();
        await root.idle();
      }
      assertEquals([...errors, ...root.store.errors], []);
      assert(root.store.first(key, "settle"), "Smoke did not settle before the deadline");
      const { entries } = await host.fold({ journal, after: 0 });
      return { entries, issues: root.issues, initialRenders, remounts: 0, suspensions: 0 };
    } finally {
      host.closeDatabase();
    }
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

spike(
  10,
  "Smoke preserves its journal under double renders, a forced remount and injected suspension",
  async () => {
    const plain = await smokeRun();
    assertEquals(plain.issues, []);
    assertEquals(plain.initialRenders, 1);
    assertEquals(journalShape(plain.entries), [
      '["read","ergonomics/main/first",{"value":1}]',
      '["read","ergonomics/main/second",{"value":2}]',
      '["settle","ergonomics/$settle",{"output":{"first":1,"second":2},"status":"done"}]',
      '["settle","ergonomics/main/$settle",{"output":{"first":1,"second":2},"status":"done"}]',
      '["timer","ergonomics/main/pause",{"fireAt":1000}]',
    ]);
    const [first] = plain.entries;
    assertEquals(first.key, [{ name: journal }, { name: "main" }, { name: "first" }]);
    const chaos = await smokeRun(first);
    assertEquals(chaos.issues, []);
    assertEquals(chaos.initialRenders, 2);
    assertEquals(chaos.remounts, 1);
    assertEquals(chaos.suspensions, 1);
    assertEquals(journalShape(chaos.entries), journalShape(plain.entries));
  },
);

spike(10, "run Examples 1 and 2 under chaos with unsuppressed lint", async () => {}, {
  blocked: "Examples 1 and 2 are absent from this checkout",
});
