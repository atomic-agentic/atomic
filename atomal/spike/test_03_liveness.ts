import { assert, assertEquals, assertExists } from "@std/assert";
import { createElement } from "react";
import { type AtomalRoot, openRoot } from "../src/renderer/root.ts";
import { settleKey } from "../src/renderer/runtime.ts";
import { ShellSiblings, TEN_MINUTES_MS, TEST_COMMAND, TEST_TIMEOUT_MS } from "./agents/live_liveness.tsx";
import { spike, startWorker, tempDb, type TestDb, type Worker } from "./harness.ts";
import { runMultiRootWorker } from "./testing/multi_root_worker.ts";

// Budget for three short reads and settlement after the timer is armed. This gives the
// renderer and SQLite 10 seconds of scheduling and I/O headroom on a busy machine.
const COMMIT_LIMIT_MS = 10_000;
const WORKER_LIMIT_MS = 30_000;
const agent = new URL("./agents/live_liveness.tsx", import.meta.url).href + "#SiblingScopes";

function recordCommitTimes(db: TestDb): void {
  // Entries have no timestamp. Record one in the insert transaction so polling lag is excluded.
  db.sql.exec(`
    PRAGMA busy_timeout = 5000;
    CREATE TABLE commit_times (seq INTEGER PRIMARY KEY, at_ms INTEGER NOT NULL);
    CREATE TRIGGER time_entry AFTER INSERT ON entries BEGIN
      INSERT INTO commit_times VALUES (NEW.seq, ROUND(unixepoch('subsec') * 1000));
    END;
  `);
}

function assertProgress(db: TestDb, sleeping: string, working: string): void {
  const timer = db.sql.prepare("SELECT key, fire_at, fired FROM timers WHERE journal = ?").get(sleeping);
  assertExists(timer, `${sleeping}: the sleeper did not arm a timer`);
  assertEquals(timer.key, `${sleeping}/sleeping/wait`);
  assertEquals(timer.fired, 0);
  const sleeperEntries = db.sql.prepare(`
    SELECT key, kind FROM entries WHERE journal = ? AND (key GLOB ? OR key = ?)
  `).all(sleeping, `${sleeping}/sleeping/*`, `${sleeping}/$settle`);
  assertEquals(sleeperEntries, [], "the sleeping scope and its root are still pending");
  assert(typeof timer.fire_at === "number" && timer.fire_at > Date.now());

  const entries = db.sql.prepare(`
    SELECT kind, key, payload, epoch, at_ms FROM entries JOIN commit_times USING (seq)
    WHERE journal = ? AND (key GLOB ? OR key = ?) AND kind != 'delivery' ORDER BY seq
  `).all(working, `${working}/working/*`, `${working}/$settle`);
  const scope = `${working}/working`;
  const expected = [
    ["read", `${scope}/first`, { value: 1 }],
    ["read", `${scope}/second`, { value: 2 }],
    ["read", `${scope}/third`, { value: 3 }],
    ["settle", `${scope}/$settle`, { status: "done", output: 3 }],
  ];
  if (sleeping !== working) expected.push(["settle", `${working}/$settle`, { status: "done", output: 3 }]);
  assertEquals(
    entries.map(({ kind, key, payload, epoch }) => {
      assert(typeof payload === "string", `${key}: missing entry payload`);
      return [kind, key, JSON.parse(payload), epoch];
    }),
    expected.map((entry) => [...entry, 1]),
  );

  const armedAt = timer.fire_at - TEN_MINUTES_MS;
  const delays = entries.map(({ key, at_ms }) => {
    assert(typeof at_ms === "number", `${key}: missing commit time`);
    assert(at_ms >= armedAt, `${key}: committed before the timer was armed`);
    return at_ms - armedAt;
  });
  const longest = Math.max(...delays);
  console.log(
    `${sleeping === working ? "sibling scope" : "second bead"} commit delays after arming: ${
      delays.join(", ")
    } ms ` +
      `(limit ${COMMIT_LIMIT_MS} ms, margin ${COMMIT_LIMIT_MS - longest} ms)`,
  );
  assert(longest <= COMMIT_LIMIT_MS, `${working}: a commit missed the ${COMMIT_LIMIT_MS} ms budget`);
}

async function waitForSibling(db: TestDb, worker: Worker): Promise<void> {
  const settled = db.sql.prepare(
    "SELECT 1 FROM entries WHERE journal = 'siblings' AND key = ? AND kind = 'settle'",
  );
  const deadline = performance.now() + WORKER_LIMIT_MS;
  const exited = worker.exit.then(() => true);
  while (settled.get("siblings/working/$settle") === undefined) {
    const issue = worker.events.find((event) => event.event === "issue" || event.event === "lost");
    assertEquals(issue, undefined, "the sibling worker reported a failure");
    assert(performance.now() < deadline, "the sibling scope did not settle before the worker deadline");
    const tick = new Promise<boolean>((resolve) => setTimeout(() => resolve(false), 20));
    if (await Promise.race([tick, exited])) {
      const status = await worker.exit;
      throw new Error(`Sibling worker exited (${status.code}) before settlement\n${await worker.stderr()}`);
    }
  }
}

spike(3, "a ten-minute sleep leaves a sibling scope free to commit", async () => {
  const db = await tempDb();
  let worker: Worker | undefined;
  try {
    recordCommitTimes(db);
    await db.host.createBead({ journal: "siblings", effects: {} });
    worker = startWorker({ db: db.path, journal: "siblings", worker: "sibling-test", agent, ttlMs: 60_000 });
    await waitForSibling(db, worker);
    assertProgress(db, "siblings", "siblings");
  } finally {
    try {
      await worker?.kill();
    } finally {
      await db.close();
    }
  }
});

spike(3, "a ten-minute sleep leaves another bead in the same process free to commit", async () => {
  const db = await tempDb();
  try {
    recordCommitTimes(db);
    await db.host.createBead({ journal: "waiting", effects: {} });
    await db.host.createBead({ journal: "working", effects: {} });
    await runMultiRootWorker({ mode: "beads", db: db.path }, WORKER_LIMIT_MS);
    assertProgress(db, "waiting", "working");
  } finally {
    await db.close();
  }
});

spike(3, "a pending test run leaves a sibling scope free to commit", async () => {
  const journal = "shell-siblings";
  const db = await tempDb();
  let root: AtomalRoot | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const started = Promise.withResolvers<void>();
  const finished = Promise.withResolvers<void>();
  const errors: unknown[] = [];
  const output = { code: 0, stdout: "tests passed", stderr: "" };
  const waiting = settleKey([{ name: journal }, { name: "test" }]);
  const working = settleKey([{ name: journal }, { name: "working" }]);
  let calls = 0;
  let phase = "the shell connector did not start";

  try {
    await db.host.createBead({ journal, effects: {} });
    const claim = await db.host.claim({ journal, worker: "shell-test", ttlMs: 60_000 });
    assert(claim.status === "held");
    root = await openRoot(
      {
        ...db.host,
        async read(request) {
          assertEquals(request, {
            connector: "shell",
            journal,
            args: TEST_COMMAND,
            timeoutMs: TEST_TIMEOUT_MS,
          });
          calls++;
          started.resolve();
          await finished.promise;
          return { connector: "shell", ...output };
        },
      },
      journal,
      claim.epoch,
      { onUncaughtError: (error) => errors.push(error) },
    );

    const timeout = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(phase)), COMMIT_LIMIT_MS);
    });
    root.render(createElement(ShellSiblings, { startSibling: false }));
    await Promise.race([started.promise, timeout]);
    phase = "the sibling did not settle while the shell connector was pending";
    root.render(createElement(ShellSiblings, { startSibling: true }));
    const sibling = await Promise.race([root.store.waitFor(working, "settle"), timeout]);
    assertEquals(sibling.payload, { status: "done", output: 3 });
    assertEquals(root.store.first(waiting, "settle"), undefined);
    assertEquals(
      root.store.first([{ name: journal }, { name: "test" }, { name: "test-run" }], "read"),
      undefined,
    );

    finished.resolve();
    phase = "the test scope did not settle after the shell connector returned";
    const test = await Promise.race([root.store.waitFor(waiting, "settle"), timeout]);
    assertEquals(test.payload, { status: "done", output });
    assert(test.seq > sibling.seq);
    assertEquals(calls, 1);
    assertEquals([...errors, ...root.store.errors, ...root.issues], []);
  } finally {
    clearTimeout(timer);
    finished.resolve();
    try {
      root?.unmount();
      await root?.idle();
    } finally {
      await db.close();
    }
  }
});
