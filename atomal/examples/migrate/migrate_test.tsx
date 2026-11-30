// The migration example on the renderer, against the example host: three packages, one depending on
// another, a steering note and a skip arriving mid-run, merges through the fake sink, a replay over
// the final journal, and the same run under chaos.

import { assert, assertEquals } from "@std/assert";
import { Profiler, type ReactNode } from "react";
import type { JournalEntry, Json, TurnPayload, TurnRequest } from "../../src/host.ts";
import { encodeKey } from "../../src/keys.ts";
import { journalShape, runChaos } from "../../src/renderer/chaos.tsx";
import { type AtomalRoot, createRoot, openRoot } from "../../src/renderer/root.ts";
import { ExampleHost, type ScriptedEdit } from "../../src/renderer/testing/example_host.ts";
import { FakeGit } from "../../src/renderer/testing/fake_git.ts";
import { Migration } from "./migrate_temporal.tsx";

const journal = "migrate-temporal";
const NOTE = "Use Temporal.PlainDate for birthdays, not ZonedDateTime";
const tick = (ms = 5) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function waitFor(ready: () => boolean, what: string, ms = 15_000): Promise<void> {
  const deadline = performance.now() + ms;
  while (!ready()) {
    assert(performance.now() < deadline, `timed out waiting for ${what}`);
    await tick(10);
  }
}

const TIME_FORMAT = "packages/time/src/format.ts";
const TIME_PARSE = "packages/time/src/parse.ts";
const BILLING = "packages/billing/src/invoice.ts";
const LEGACY = "packages/legacy/src/report.ts";

function repository(): FakeGit {
  return new FakeGit({
    [TIME_FORMAT]:
      'import moment from "moment";\nexport const format = (d) => moment(d).format("YYYY-MM-DD");\n',
    [TIME_PARSE]: "import moment from 'moment';\nexport const parse = (s) => moment(s);\n",
    [BILLING]: 'import moment from "moment";\nimport { format } from "@acme/time";\n' +
      'export const due = (d) => format(moment(d).add(30, "days"));\n',
    [LEGACY]: 'import moment from "moment";\nexport const stamp = () => moment().unix();\n',
  }, [
    { name: "@acme/billing", path: "packages/billing", deps: ["@acme/time"] },
    { name: "@acme/legacy", path: "packages/legacy", deps: [] },
    { name: "@acme/time", path: "packages/time", deps: [] },
  ]);
}

const migrated = {
  [TIME_FORMAT]: "export const format = (d) => Temporal.PlainDate.from(d).toString();\n",
  [TIME_PARSE]: "export const parse = (s) => Temporal.PlainDate.from(s);\n",
  [BILLING]: 'import { format } from "@acme/time";\nexport const due = (d) => format(d.add({ days: 30 }));\n',
  [LEGACY]: "export const stamp = () => Temporal.Now.instant().epochSeconds;\n",
};

/**
 * The steered run: `@acme/time` takes two turns (its first leaves `parse.ts` on moment), and while
 * its first turn and `@acme/legacy`'s first turn are both running, an operator posts a note and then
 * skips `@acme/legacy`. The time package's first turn finishes only after both posts, so every run
 * sees the same order.
 */
function steeredHost(): ExampleHost {
  const turns: Record<string, ScriptedEdit[]> = {
    "@acme/time": [
      {
        output: "Migrated format.ts; parse.ts is next.",
        edits: { [TIME_FORMAT]: migrated[TIME_FORMAT] },
        gate: "steered",
      },
      { output: "Migrated parse.ts.", edits: { [TIME_PARSE]: migrated[TIME_PARSE] } },
    ],
    "@acme/legacy": [{ output: "never finishes", gate: "never" }],
    "@acme/billing": [{ output: "Migrated invoice.ts.", edits: { [BILLING]: migrated[BILLING] } }],
  };
  const firsts = new Set<string>();
  return new ExampleHost({
    git: repository(),
    turns,
    channels: { steer: ["operators"] },
    onTurn: (req: TurnRequest, host: ExampleHost) => {
      if (req.key.at(-1)?.id !== "1" || req.key.at(-1)?.attempt !== undefined) return;
      firsts.add(req.agent.worktree);
      if (firsts.size === 2 && firsts.has("@acme/time") && firsts.has("@acme/legacy")) {
        host.post("steer", { kind: "note", text: NOTE }, "operators");
        host.post("steer", { kind: "skip", pkg: "@acme/legacy" }, "operators");
        host.open("steered");
      }
    },
  });
}

/** A run where `@acme/time` migrates but fails its check, so `@acme/billing` is blocked. */
function failingHost(): ExampleHost {
  return new ExampleHost({
    git: repository(),
    turns: {
      "@acme/time": [{
        output: "Migrated both files.",
        edits: { [TIME_FORMAT]: `${migrated[TIME_FORMAT]}// BROKEN\n`, [TIME_PARSE]: migrated[TIME_PARSE] },
      }],
      "@acme/legacy": [{ output: "Migrated report.ts.", edits: { [LEGACY]: migrated[LEGACY] } }],
    },
    channels: { steer: ["operators"] },
  });
}

function rootResult(host: ExampleHost): Json | undefined {
  const entry = host.journalEntries(journal).find((e) =>
    e.kind === "settle" && encodeKey(e.key) === `${journal}/$settle`
  );
  return entry === undefined ? undefined : (entry.payload as { output: Json }).output;
}

async function runLive(host: ExampleHost): Promise<JournalEntry[]> {
  const root = createRoot(host, journal, 1, { watchMs: 5 });
  try {
    root.render(<Migration />);
    await waitFor(() => rootResult(host) !== undefined, "the migration to settle");
    await root.idle();
    await tick(30);
    await root.idle();
    assertEquals(root.issues, []);
    assertEquals(root.store.errors, []);
  } finally {
    root.unmount();
    await root.idle();
  }
  return [...host.journalEntries(journal)];
}

function turnsOf(host: ExampleHost, worktree: string): TurnRequest[] {
  return host.requests("turn").filter((t) => t.agent.worktree === worktree);
}

const scopeOf = (pkg: string) => `${journal}/packages/${encodeKey([{ name: pkg }])}`;

Deno.test("the migration runs three packages in dependency order, steered mid-run, and replays from its journal", async () => {
  const host = steeredHost();
  let replay: AtomalRoot | undefined;
  try {
    await runLive(host);

    // The result, exactly as the example computes it.
    assertEquals(rootResult(host), {
      migrated: ["@acme/billing", "@acme/time"],
      skipped: ["@acme/legacy"],
      failed: [],
      blocked: [],
    });

    // The note arrived while the time package's first turn ran, and reached its next turn's input,
    // beside what the check reported.
    const time = turnsOf(host, "@acme/time");
    assertEquals(time.map((t) => t.key.at(-1)), [{ name: "$turn", id: "1" }, { name: "$turn", id: "2" }]);
    assert(!time[0].input.includes(NOTE), "the first turn started before the note");
    assertEquals(time[1].input, `Turn\n## Notes from the team\n${NOTE}\n\nUntil\n${TIME_PARSE}\n`);
    assertEquals(
      time[1].after?.commit,
      host.journalEntries(journal).map((e) => e.payload as unknown as TurnPayload)
        .find((p) => p.turnId === "@acme/time-1")?.commit,
    );
    // The dependent package started after its dependency, and saw the note from its first turn.
    const [billing] = turnsOf(host, "@acme/billing");
    assert(billing.input.endsWith(`Turn\n## Notes from the team\n${NOTE}`), billing.input);
    assert(
      host.requests("turn").indexOf(billing) > host.requests("turn").indexOf(time[1]),
      "billing waited for time",
    );

    // The skip rendered a <Cancel> for the package's scope, which aborted its running turn.
    const commands = host.requests("command").map((c) => ({ key: encodeKey(c.key), command: c.command }));
    assertEquals(commands, [{ key: scopeOf("@acme/legacy"), command: "cancel" }]);
    const legacyTurns = host.journalEntries(journal).filter((e) =>
      e.kind === "turn" && encodeKey(e.key).startsWith(scopeOf("@acme/legacy"))
    );
    assertEquals(legacyTurns.map((e) => (e.payload as unknown as TurnPayload).status), ["interrupted"]);
    assertEquals(turnsOf(host, "@acme/legacy").length, 1, "a cancelled agent starts no new turn");

    // One merge per migrated package, each delivered once.
    assertEquals([...host.sink.merged].sort(), ["@acme/billing", "@acme/time"]);
    assertEquals([...host.sink.deliveries.values()], [1, 1]);
    const main = host.git.files(host.git.main);
    assertEquals(
      [main[TIME_FORMAT], main[TIME_PARSE], main[BILLING]],
      [migrated[TIME_FORMAT], migrated[TIME_PARSE], migrated[BILLING]],
    );
    assert(main[LEGACY].includes("moment"), "the skipped package is untouched on main");

    // Replay: the whole run, recovered from its final journal, renders once and changes nothing.
    const before = host.journalEntries(journal).length;
    const calls = host.calls.length;
    let commits = 0;
    replay = await openRoot(host, journal, 1, { watchMs: 5 });
    replay.render(
      <Profiler id="migration" onRender={() => commits++}>
        <Migration />
      </Profiler>,
    );
    await tick(100);
    await replay.idle();
    assertEquals(replay.issues, []);
    assertEquals(commits, 1, "the recovered tree renders once");
    assertEquals(host.journalEntries(journal).length, before, "the replay adds no entry");
    const made = host.calls.slice(calls).filter((c) => c.method !== "fold");
    // Known gap, outside this example's files: on mount, `signal` registers its reader again, each
    // `<Cancel>` sends its command again, and the root's `<Result>` appends its settlement again. The
    // host answers each with what it already holds. No turn, read, proposal or hold is made.
    assertEquals(made.map((c) => c.method).sort(), ["append", "command", "readSignals"]);
    assertEquals(
      host.requests("append").at(-1)?.entries.map((e) => `${e.kind} ${encodeKey(e.key)}`),
      [`settle ${journal}/$settle`],
    );
  } finally {
    replay?.unmount();
    await replay?.idle();
    host.shutdown();
  }
});

Deno.test("a package that fails its check is reported failed, and its dependent blocked", async () => {
  const host = failingHost();
  try {
    await runLive(host);
    assertEquals(rootResult(host), {
      migrated: ["@acme/legacy"],
      skipped: [],
      failed: ["@acme/time"],
      blocked: ["@acme/billing"],
    });
    assertEquals(host.sink.merged, ["@acme/legacy"]);
    assertEquals(turnsOf(host, "@acme/billing"), [], "a blocked package never starts");
    const errors = host.journalEntries(journal).filter((e) => e.kind === "error").map((e) =>
      encodeKey(e.key)
    );
    assertEquals(errors.sort(), [`${scopeOf("@acme/time")}/$error`, `${scopeOf("@acme/time")}/check/$error`]);
  } finally {
    host.shutdown();
  }
});

Deno.test("under chaos the steered migration records the same journal shape", async () => {
  const plainHost = steeredHost();
  const chaosHost = steeredHost();
  try {
    const plain = await runLive(plainHost);
    const chaos = await runChaos({
      host: chaosHost,
      journal,
      epoch: 1,
      element: <Migration />,
      seed: 7,
      remounts: 1,
      remountEveryMs: 40,
      settleMs: 6_000,
    });
    assertEquals(chaos.issues, []);
    assert(rootResult(chaosHost) !== undefined, "the chaos run settled");
    assert(chaos.remounts >= 1, "the tree was remounted");
    assertEquals(journalShape(chaos.entries), journalShape(plain));
    assertEquals([...chaosHost.sink.deliveries.values()], [1, 1], "one delivery per merge under chaos too");
  } finally {
    plainHost.shutdown();
    chaosHost.shutdown();
  }
});
