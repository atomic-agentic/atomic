import { assert, assertEquals, assertStringIncludes } from "@std/assert";
import { createElement, Suspense, useLayoutEffect } from "react";
import { Migration } from "../examples/migrate/migrate_temporal.tsx";
import { assertAgentsLint, assertNoSuppressions } from "../lint/lint_agents.ts";
import type { JournalEntry, Key } from "../src/host.ts";
import { keyEquals } from "../src/keys.ts";
import { openReferenceHost } from "../src/refhost/sqlite_host.ts";
import { type ChaosRun, journalShape, runChaos } from "../src/renderer/chaos.tsx";
import { createRoot, openRoot } from "../src/renderer/root.ts";
import { settleKey } from "../src/renderer/runtime.ts";
import { ExampleHost } from "../src/renderer/testing/example_host.ts";
import { FakeGit } from "../src/renderer/testing/fake_git.ts";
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

async function assertUnsuppressedLint(paths: string[]): Promise<void> {
  for (const path of paths) {
    assertNoSuppressions(path, await Deno.readTextFile(new URL(path, projectDir)));
  }
  await assertAgentsLint(paths);
}

spike(10, "all available agent files pass lint with no suppressions", async () => {
  const spikeFiles = (await agentFiles("spike/agents")).filter((path) =>
    !path.split("/").at(-1)!.startsWith("lint_")
  );
  assert(spikeFiles.length > 0, "expected at least one spike agent");
  await assertUnsuppressedLint([...spikeFiles, ...await examples()].sort());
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

const migration = "migrate-temporal";
const migrationScope = [{ name: migration }];
const firstPackage = settleKey([...migrationScope, { name: "packages" }, { name: "@acme/time" }]);
const migrationResult = settleKey(migrationScope);

function steeredMigrationHost(pauseBilling = false): ExampleHost {
  const timeFormat = "packages/time/src/format.ts";
  const timeParse = "packages/time/src/parse.ts";
  const billing = "packages/billing/src/invoice.ts";
  const git = new FakeGit({
    [timeFormat]:
      'import moment from "moment";\nexport const format = (d) => moment(d).format("YYYY-MM-DD");\n',
    [timeParse]: "import moment from 'moment';\nexport const parse = (s) => moment(s);\n",
    [billing]: 'import moment from "moment";\nimport { format } from "@acme/time";\n' +
      'export const due = (d) => format(moment(d).add(30, "days"));\n',
    "packages/legacy/src/report.ts":
      'import moment from "moment";\nexport const stamp = () => moment().unix();\n',
  }, [
    { name: "@acme/billing", path: "packages/billing", deps: ["@acme/time"] },
    { name: "@acme/legacy", path: "packages/legacy", deps: [] },
    { name: "@acme/time", path: "packages/time", deps: [] },
  ]);
  const started = new Set<string>();
  return new ExampleHost({
    git,
    turns: {
      "@acme/time": [
        {
          output: "Migrated format.ts; parse.ts is next.",
          edits: { [timeFormat]: "export const format = (d) => Temporal.PlainDate.from(d).toString();\n" },
          gate: "steered",
        },
        {
          output: "Migrated parse.ts.",
          edits: { [timeParse]: "export const parse = (s) => Temporal.PlainDate.from(s);\n" },
        },
      ],
      "@acme/legacy": [{ output: "never finishes", gate: "never" }],
      "@acme/billing": [{
        output: "Migrated invoice.ts.",
        edits: {
          [billing]:
            'import { format } from "@acme/time";\nexport const due = (d) => format(d.add({ days: 30 }));\n',
        },
        ...(pauseBilling ? { gate: "resume" } : {}),
      }],
    },
    channels: { steer: ["operators"] },
    onTurn(req, host) {
      if (req.agent.worktree !== "@acme/time" && req.agent.worktree !== "@acme/legacy") return;
      if (started.size === 2) return;
      started.add(req.agent.worktree);
      if (started.size === 2) {
        host.post(
          "steer",
          { kind: "note", text: "Use Temporal.PlainDate for birthdays, not ZonedDateTime" },
          "operators",
        );
        host.post("steer", { kind: "skip", pkg: "@acme/legacy" }, "operators");
        host.open("steered");
      }
    },
  });
}

function observeMigration() {
  const rendersPerCommit: number[] = [];
  let renders = 0;
  function ObservedMigration() {
    renders++;
    useLayoutEffect(() => {
      // StrictMode can replay this effect without another render.
      if (renders === 0) return;
      rendersPerCommit.push(renders);
      renders = 0;
    });
    // Let the probe commit while the migration's first read suspends.
    return createElement(Suspense, { fallback: null }, createElement(Migration));
  }
  return { element: createElement(ObservedMigration), rendersPerCommit };
}

function migrationEntry(host: ExampleHost, key: Key, kind: JournalEntry["kind"]): JournalEntry | undefined {
  return host.journalEntries(migration).find((entry) => entry.kind === kind && keyEquals(entry.key, key));
}

function migrationSettle(host: ExampleHost, key: Key): JournalEntry | undefined {
  return migrationEntry(host, key, "settle");
}

function packageRetirements(name: string): Key[] {
  const pkg = [...migrationScope, { name: "packages" }, { name }];
  return [[], ["check"], ["merge"], ["migrate"], ["migrate", "migrator"]].map((parts) => [
    ...pkg,
    ...parts.map((name) => ({ name })),
    { name: "$retired" },
  ]);
}

async function runMigrationUntil(host: ExampleHost, key: Key, retired: Key[]): Promise<void> {
  const errors: unknown[] = [];
  const root = createRoot(host, migration, 1, { watchMs: 5, onUncaughtError: (error) => errors.push(error) });
  const observed = observeMigration();
  // Settlement can precede the parent commit that removes a completed package.
  // Wait for those removals before stopping the root, whose teardown leaves scopes replayable.
  const complete = () =>
    migrationSettle(host, key) && retired.every((key) => migrationEntry(host, key, "admission"));
  try {
    root.render(observed.element);
    const deadline = performance.now() + 15_000;
    while (
      !complete() && errors.length === 0 && root.store.errors.length === 0 &&
      root.issues.length === 0 && performance.now() < deadline
    ) {
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
  } finally {
    root.unmount();
    await root.idle();
  }
  assertEquals([...errors, ...root.store.errors], []);
  assertEquals(root.issues, []);
  assert(
    complete(),
    `migration did not settle and retire its scopes for ${JSON.stringify(key)} before the deadline`,
  );
  assertEquals(observed.rendersPerCommit, [1]);
}

spike(10, "Example 2 under chaos with unsuppressed lint", async () => {
  const paths = (await agentFiles("examples/migrate")).sort();
  assert(paths.length > 0, "expected migration example files");
  await assertUnsuppressedLint(paths);

  const timeRetirements = packageRetirements("@acme/time");
  const plainHost = steeredMigrationHost();
  let plain: string[];
  try {
    await runMigrationUntil(plainHost, migrationResult, [
      ...timeRetirements,
      ...packageRetirements("@acme/billing"),
    ]);
    assertEquals(migrationSettle(plainHost, migrationResult)?.payload, {
      status: "done",
      output: {
        migrated: ["@acme/billing", "@acme/time"],
        skipped: ["@acme/legacy"],
        failed: [],
        blocked: [],
      },
    });
    plain = journalShape(plainHost.journalEntries(migration));
  } finally {
    plainHost.shutdown();
  }

  const recoverySeed = 29;
  for (const seed of [7, 13, 23, recoverySeed]) {
    const recover = seed === recoverySeed;
    const host = steeredMigrationHost(recover);
    try {
      if (recover) {
        await runMigrationUntil(host, firstPackage, timeRetirements);
        assertEquals(host.sink.merged, ["@acme/time"], "only the first package merged before recovery");
        assertEquals(
          migrationSettle(host, migrationResult),
          undefined,
          "reopen before the migration settles",
        );
        host.open("resume");
      }
      const observed = observeMigration();
      // runChaos opens a new root, folding the same host's journal before rendering.
      const chaos = await runChaos({
        host,
        journal: migration,
        epoch: 1,
        element: observed.element,
        seed,
        suspendRate: 1,
        remounts: 1,
        remountEveryMs: 40,
        settleMs: 6_000,
      });
      assertEquals(chaos.issues, []);
      assert(chaos.remounts >= 1, `seed ${seed} must remount`);
      assertEquals(
        observed.rendersPerCommit,
        Array.from({ length: chaos.remounts + 1 }, () => 2),
        `seed ${seed} double-renders the probe on each mount`,
      );
      if (recover) assert(chaos.suspensions > 0, `seed ${seed} must suspend while replaying a recorded read`);
      assertEquals(journalShape(chaos.entries), plain, `seed ${seed} must preserve the plain journal shape`);
      assertEquals([...host.sink.deliveries.values()], [1, 1], `seed ${seed} delivers each merge once`);
      console.log(
        `Example 2 seed ${seed}${recover ? " (recovery)" : ""}, ` +
          `probe double renders=${observed.rendersPerCommit.length}, remounts=${chaos.remounts}, ` +
          `injected suspensions=${chaos.suspensions}`,
      );
    } finally {
      host.shutdown();
    }
  }
});

spike(10, "Example 1 under chaos with unsuppressed lint", async () => {
  const paths = (await agentFiles("examples/fix_ci")).sort();
  assert(paths.includes("examples/fix_ci/fix_ci.tsx"), "expected the Fix CI agent");
  await assertUnsuppressedLint(paths);

  // Reuse the example's two-round run, approval gate and exactly-once sink assertions.
  const acceptance = "Fix CI under chaos records the same journal shape and sink deliveries";
  const output = await new Deno.Command(Deno.execPath(), {
    cwd: projectDir,
    args: [
      "test",
      "--cached-only",
      "--allow-env=NODE_ENV",
      "--reporter=pretty",
      "--filter",
      `/^${acceptance}$/`,
      "examples/fix_ci/fix_ci_test.tsx",
    ],
    env: { NO_COLOR: "1" },
    signal: AbortSignal.timeout(30_000),
  }).output();
  const decoder = new TextDecoder();
  const stdout = decoder.decode(output.stdout);
  assertEquals(output.code, 0, stdout + decoder.decode(output.stderr));
  assertStringIncludes(stdout, `${acceptance} ... ok`);
  assertStringIncludes(stdout, "ok | 1 passed | 0 failed");
});
