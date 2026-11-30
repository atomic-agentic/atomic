import { assert, assertEquals } from "@std/assert";
import { assertAgentsLint, lintAgents } from "../lint/lint_agents.ts";
import type { Json } from "../src/host.ts";
import { settledOutput, spike, startWorker, tempDb } from "./harness.ts";

const duplicates = [
  {
    file: "lint_dup_a.tsx",
    component: "DuplicateScopes",
    shared: "shared",
    message: "two scopes with the key scopes/shared under one parent: give each its own name, id or key",
    recorded: [{ key: "scopes/shared/first", kind: "read", payload: { value: "first" } }],
  },
  {
    file: "lint_dup_container.tsx",
    component: "DuplicateChildKeys",
    shared: "fanout",
    message: 'two children of <Parallel> in scopes/fanout have the key "shared"',
    recorded: [],
  },
];
const retry = { file: "lint_retry_a.tsx", component: "MissingAttempt" };
const clean = { file: "lint_retry_clean.tsx", component: "ExplicitAttempts" };
const journal = "scopes";

spike(5, "duplicate scope names, duplicate child keys and missing retry attempts fail lint", async () => {
  for (
    const { file, rule } of [
      ...duplicates.map(({ file }) => ({ file, rule: "duplicate-scope-name" })),
      { file: retry.file, rule: "retry-without-attempt" },
    ]
  ) {
    const path = `spike/agents/${file}`;
    const output = await lintAgents([path], ["--json"]);
    const stderr = new TextDecoder().decode(output.stderr);
    assertEquals(output.code, 1, stderr);
    const report = JSON.parse(new TextDecoder().decode(output.stdout)) as {
      diagnostics: { filename: string; code: string }[];
      errors: unknown[];
    };
    assertEquals(report.errors, []);
    assertEquals(
      report.diagnostics.map(({ filename, code }) => [filename, code]),
      [[new URL(`./agents/${file}`, import.meta.url).href, `atomal/${rule}`]],
    );
  }
  await assertAgentsLint([`spike/agents/${clean.file}`]);
});

interface Row {
  key: string;
  kind: string;
  payload: Json;
}

async function runFixture({ file, component }: { file: string; component: string }, expected: Json) {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal, effects: {} });
    const worker = startWorker({
      db: db.path,
      journal,
      worker: "scope-test",
      agent: `${new URL(`./agents/${file}`, import.meta.url).href}#${component}`,
      ttlMs: 2_000,
    });
    try {
      try {
        await worker.next((event) => event.event === "closed");
      } catch (error) {
        await worker.kill();
        const rows = db.sql.prepare("SELECT key, kind, payload FROM entries WHERE journal = ? ORDER BY seq")
          .all(journal);
        throw new Error(
          `${file}: ${JSON.stringify(worker.events)}\n${JSON.stringify(rows)}\n${await worker.stderr()}`,
          { cause: error },
        );
      }
      assertEquals((await worker.exit).code, 0, await worker.stderr());
      assertEquals(worker.events.at(-1), { event: "closed", status: "done" });
      assertEquals(worker.events.filter((event) => event.event === "issue"), []);
      assertEquals(settledOutput(worker), expected);
      return db.sql.prepare("SELECT key, kind, payload FROM entries WHERE journal = ? ORDER BY seq")
        .all(journal).map(({ key, kind, payload }): Row => {
          assert(typeof key === "string" && typeof kind === "string" && typeof payload === "string");
          return { key, kind, payload: JSON.parse(payload) };
        });
    } finally {
      await worker.kill();
    }
  } finally {
    await db.close();
  }
}

function assertBoundary(rows: Row[], message: string): void {
  assertEquals(rows.filter(({ kind }) => kind === "error"), [
    { key: `${journal}/$error`, kind: "error", payload: { name: "DuplicateKey", message } },
  ]);
}

function underScope(rows: Row[], scope: string): Row[] {
  const key = `${journal}/${scope}`;
  return rows.filter((row) => row.key === key || row.key.startsWith(`${key}/`));
}

spike(5, "duplicate scopes never share a key silently in a reference-host worker", async () => {
  for (const fixture of duplicates) {
    const rows = await runFixture(fixture, "refused");
    assertBoundary(rows, fixture.message);
    assertEquals(underScope(rows, fixture.shared), fixture.recorded, fixture.file);
  }
});

spike(5, "retrying a retired scope without an attempt cannot write under its old key", async () => {
  const rows = await runFixture(retry, "refused");
  assertBoundary(
    rows,
    "the scope scopes/triage already finished and left the tree; a retry needs a new attempt",
  );
  const attemptStateKey: Json = [{ name: journal }, { name: "$state", id: "attempt" }];
  assertEquals(underScope(rows, "triage"), [
    { key: "scopes/triage/first", kind: "read", payload: { value: "first" } },
    { key: "scopes/triage/$settle", kind: "settle", payload: { status: "done", output: "first" } },
    {
      key: "scopes/triage/$settle",
      kind: "delivery",
      payload: { sets: [{ key: attemptStateKey, value: 2 }] },
    },
  ]);
  assertEquals(underScope(rows, "$advance#retry"), [
    { key: "scopes/$advance#retry", kind: "read", payload: { value: null } },
    {
      key: "scopes/$advance#retry",
      kind: "delivery",
      payload: { sets: [{ key: attemptStateKey, value: 3 }] },
    },
  ]);
});

spike(5, "a new attempt records its own settlement", async () => {
  const rows = await runFixture(clean, "second");
  assertEquals(rows.filter(({ kind }) => kind === "error"), []);
  assertEquals(rows.filter(({ kind }) => kind === "settle"), [
    { key: "scopes/triage@1/$settle", kind: "settle", payload: { status: "done", output: "first" } },
    { key: "scopes/triage@2/$settle", kind: "settle", payload: { status: "done", output: "second" } },
    { key: "scopes/$settle", kind: "settle", payload: { status: "done", output: "second" } },
  ]);
});

spike(5, "refuse a retry without an attempt after moving to another worker process", async () => {}, {
  blocked: "scope retirement is held in memory and a recovered worker starts with an empty registry",
});
