import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import { createElement } from "react";
import type { Json } from "../src/host.ts";
import { openReferenceHost } from "../src/refhost/sqlite_host.ts";
import { Prompt } from "../src/renderer/elements.tsx";
import { type AtomalRoot, openRoot } from "../src/renderer/root.ts";
import { Discarded, Hideable, KeyedCancel } from "./agents/commit_suspense.tsx";
import { spike, startWorker, tempDb, type TestDb } from "./harness.ts";

const journal = "commit-only";
const boundary = new URL("./agents/commit_boundary.tsx", import.meta.url).href + "#CommitBoundary";

function entries(db: TestDb) {
  return db.sql.prepare(`
    SELECT kind, key, payload FROM entries
    WHERE journal = ? AND kind IN ('command', 'error', 'settle') ORDER BY seq
  `).all(journal).map(({ kind, key, payload }) => {
    assert(typeof payload === "string");
    return { kind, key, payload: JSON.parse(payload) as Json };
  });
}

function commandKeys(db: TestDb) {
  return db.sql.prepare(
    "SELECT key, command, seq FROM renderer_commands WHERE journal = ? ORDER BY seq",
  ).all(journal);
}

function cancel(target: string, reason?: string) {
  return {
    kind: "command",
    key: `${journal}/${target}`,
    payload: { command: "cancel", from: "renderer", ...(reason === undefined ? {} : { reason }) },
  };
}

async function until(message: string, predicate: () => boolean): Promise<void> {
  const deadline = performance.now() + 5_000;
  while (!predicate()) {
    assert(performance.now() < deadline, message);
    await delay(10);
  }
}

async function withRoot(run: (db: TestDb, root: AtomalRoot) => Promise<void>, strict = false): Promise<void> {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const claim = await db.host.claim({ journal, worker: "in-process", ttlMs: 30_000 });
    assert(claim.status === "held", `expected a held claim, got ${claim.status}`);
    const uncaught: unknown[] = [];
    const root = await openRoot(db.host, journal, claim.epoch, {
      strict,
      onUncaughtError: (error) => uncaught.push(error),
    });
    try {
      await run(db, root);
    } finally {
      root.unmount();
      await root.idle();
    }
    assertEquals(uncaught, []);
    assertEquals(root.issues, []);
  } finally {
    await db.close();
  }
}

function shows(root: AtomalRoot, text: string): boolean {
  return root.container.children.some(
    (child) =>
      child.kind === "prompt" && child.children.some(
        (content) => content.kind === "text" && content.text === text,
      ),
  );
}

// An in-process root exposes render counts and host instance identity between commits.
for (const strict of [false, true]) {
  spike(
    2,
    strict ? "discarded StrictMode double render records nothing" : "discarded render records nothing",
    () =>
      withRoot(async (db, root) => {
        const pending = Promise.withResolvers<void>();
        const renders: string[] = [];
        root.render(createElement(Discarded, {
          pending: pending.promise,
          onRequestsRender: () => renders.push("requests"),
          onWaitRender: () => renders.push("wait"),
        }));
        await until("Suspense committed the fallback", () => shows(root, "waiting"));
        assertEquals(
          renders.slice(0, renders.indexOf("wait") + 1),
          strict ? ["requests", "requests", "wait"] : ["requests", "wait"],
          "the request component renders before its sibling first suspends",
        );
        await root.idle();
        assertEquals(entries(db), []);
        assertEquals(commandKeys(db), []);

        root.render(createElement(Prompt, null, "replacement"));
        await until("the replacement committed", () => shows(root, "replacement"));
        pending.resolve();
        await root.idle();
        assertEquals(entries(db), []);
        assertEquals(commandKeys(db), []);
      }, strict),
  );
}

spike(2, "hiding and revealing a committed Cancel keeps one command", () =>
  withRoot(async (db, root) => {
    const pending = Promise.withResolvers<void>();
    const expected = [cancel("branch/loser")];
    root.render(createElement(Hideable));
    await until("the initial Cancel committed", () => entries(db).length > 0);
    const [instance] = root.container.children;
    assert(instance?.kind === "request");
    assertEquals(instance.hidden, false);
    assertEquals(entries(db), expected);
    const recorded = commandKeys(db);
    assertEquals(recorded.map(({ key, command }) => ({ key, command })), [
      { key: `${journal}/branch/loser`, command: "cancel" },
    ]);

    root.render(createElement(Hideable, { pending: pending.promise }));
    await until("the scope hid its Cancel", () => instance.hidden);
    await root.idle();
    assert(root.container.children.includes(instance), "hiding keeps the committed Cancel attached");
    assertEquals(entries(db), expected);
    assertEquals(commandKeys(db), recorded);

    pending.resolve();
    await until("the scope revealed its Cancel", () => !instance.hidden);
    await root.idle();
    assert(root.container.children.includes(instance), "revealing keeps the same Cancel attached");
    assertEquals(entries(db), expected);
    assertEquals(commandKeys(db), recorded);
  }));

spike(2, "an error boundary removes a committed Cancel and keeps the command", async () => {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const worker = startWorker({ db: db.path, journal, worker: "boundary", agent: boundary, ttlMs: 750 });
    try {
      await worker.next((event) => event.event === "rendered");
      await until("the worker committed Cancel before the boundary failed", () => entries(db).length > 0);
      assertEquals(entries(db), [cancel("loser")]);
      const recorded = commandKeys(db);
      assertEquals(recorded.map(({ key, command }) => ({ key, command })), [
        { key: `${journal}/loser`, command: "cancel" },
      ]);

      const operator = openReferenceHost({ path: db.path, channels: { trigger: { from: ["operator"] } } });
      try {
        await operator.post({ channel: "trigger", from: "operator", message: "throw" });
      } finally {
        operator.closeDatabase();
      }
      await worker.next((event) => event.event === "closed");
      assertEquals((await worker.exit).code, 0, await worker.stderr());
      assertEquals(worker.events.filter((event) => event.event === "issue"), []);
      assertEquals(entries(db), [
        cancel("loser"),
        {
          kind: "error",
          key: `${journal}/$error`,
          payload: { name: "Error", message: "commit spike boundary failure" },
        },
        {
          kind: "settle",
          key: `${journal}/$settle`,
          payload: { status: "done", output: "caught" },
        },
      ]);
      assertEquals(commandKeys(db), recorded);
    } finally {
      await worker.kill();
    }
  } finally {
    await db.close();
  }
});

spike(
  2,
  "remounting Cancel records another command only for a new target",
  () =>
    withRoot(async (db, root) => {
      async function mount(reactKey: string, scope: string) {
        const previous = root.container.children[0];
        root.render(createElement(KeyedCancel, { reactKey, scope }));
        await until(`Cancel at React key ${reactKey} mounted`, () => {
          const [instance] = root.container.children;
          return instance?.kind === "request" && instance.mounted && instance !== previous;
        });
        await root.idle();
      }

      await mount("first", "loser");
      assertEquals(entries(db), [cancel("loser", "first")]);
      const recorded = commandKeys(db);
      await mount("same-target", "loser");
      assertEquals(entries(db), [cancel("loser", "first")]);
      assertEquals(commandKeys(db), recorded);
      await mount("new-target", "other");
      assertEquals(entries(db), [cancel("loser", "first"), cancel("other", "new-target")]);
      assertEquals(commandKeys(db).map(({ key, command }) => ({ key, command })), [
        { key: `${journal}/loser`, command: "cancel" },
        { key: `${journal}/other`, command: "cancel" },
      ]);
    }),
);

for (const [element, method] of [["Effect", "propose"], ["Ask", "ask"]]) {
  for (
    const scenario of [
      "discarded before commit issues nothing",
      "stays in force while hidden and is not reissued on reveal",
      "is held when an error boundary removes it",
      "is held and resumed across a React remount under the same request key",
    ]
  ) {
    const blocked = `the reference host does not implement ${method} or hold`;
    spike(2, `${element} ${scenario}`, async () => {
      throw new Error(blocked);
    }, { blocked });
  }
}
