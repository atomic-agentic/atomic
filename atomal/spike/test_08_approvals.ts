import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import type { Json, Key, OutcomePayload, ProposeRequest, ToolRef } from "../src/host.ts";
import { encodeKey } from "../src/keys.ts";
import { openReferenceHost, type ReferenceHost } from "../src/refhost/sqlite_host.ts";
import { spike, tempDb, type TestDb } from "./harness.ts";

const ledgerBlocked = "the reference host's effect ledger does not serve approvals or caps";
const totalBlocked =
  "the reference host's effect ledger does not serve caps, and the host contract has no running-total policy " +
  "for selecting the input amount and declaring an aggregation scope, window and threshold";
const tool: ToolRef = { name: "sink", binding: { channel: "approved" } };
const input = { amount: 6 };

interface Send {
  binding: Json;
  input: Json;
}

function hostWithSink(path: string, sends: Send[]): ReferenceHost {
  return openReferenceHost({
    path,
    tools: [{
      name: tool.name,
      dedupesById: false,
      send(_operationId, binding, input) {
        sends.push({ binding, input });
        return Promise.resolve("sent");
      },
    }],
  });
}

async function claim(host: ReferenceHost, journal: string) {
  const result = await host.claim({ journal, worker: journal, ttlMs: 30_000 });
  assert(result.status === "held", `${journal} could not claim its journal: ${result.status}`);
  return result.epoch;
}

async function outcome(host: ReferenceHost, key: Key): Promise<OutcomePayload> {
  const journal = key[0].name;
  const request = encodeKey(key);
  const deadline = performance.now() + 5_000;
  let after = 0;
  while (performance.now() < deadline) {
    const page = await host.fold({ journal, after, waitMs: 50 });
    const found = page.entries.find((entry) => entry.kind === "outcome" && encodeKey(entry.key) === request);
    if (found) return found.payload as unknown as OutcomePayload;
    after = page.head;
  }
  throw new Error(`No outcome recorded for ${request}`);
}

async function propose(host: ReferenceHost, request: ProposeRequest): Promise<OutcomePayload> {
  const proposed = await host.propose(request);
  assertEquals(proposed.status, "new", "each proposal has a fresh key");
  return await outcome(host, request.key);
}

async function changedApproval(): Promise<void> {
  const sends: Send[] = [];
  const db = await tempDb();
  try {
    const host = hostWithSink(db.path, sends);
    try {
      for (
        const [journal, candidate, expected] of [
          ["changed-input", { tool, input: { amount: 7 } }, "refused"],
          ["changed-binding", { tool: { ...tool, binding: { channel: "other" } }, input }, "refused"],
          ["unchanged", { tool, input }, "done"],
        ] as const
      ) {
        await host.createBead({ journal, effects: { [tool.name]: {} } });
        const epoch = await claim(host, journal);
        const askKey = [{ name: journal }, { name: "approve" }];
        const gate = await host.ask({
          journal,
          epoch,
          key: askKey,
          question: "Approve this send?",
          about: { tool, input },
        });
        assertEquals(gate.status, "new");
        await host.answer({ gateId: gate.gateId, status: "done", by: "reviewer" });
        const approval = await outcome(host, askKey);
        assertEquals(approval.status, "done");
        assertEquals(approval.by, "reviewer");
        assert(typeof approval.outcomeId === "string" && approval.outcomeId.length > 0);

        const before = sends.length;
        const result = await propose(host, {
          journal,
          epoch,
          key: [{ name: journal }, { name: "send" }],
          ...candidate,
          approvedBy: approval.outcomeId,
        });
        assertEquals(result.status, expected, journal);
        await host.drain();
        assertEquals(sends.slice(before), expected === "done" ? [{ binding: tool.binding, input }] : []);
        if (expected === "refused") {
          const control = await propose(host, {
            journal,
            epoch,
            key: [{ name: journal }, { name: "without-approval" }],
            ...candidate,
          });
          assertEquals(control.status, "done", `${journal} is allowed without the mismatched approval`);
          await host.drain();
          assertEquals(sends.slice(before), [{ binding: candidate.tool.binding, input: candidate.input }]);
        }
      }
    } finally {
      host.closeDatabase();
    }
  } finally {
    await db.close();
  }
}

// These two processes each hold a different bead and wait for the same start signal.
// They use the reference host directly so each process can register its own local sink.
async function capWorker(path: string, journal: string): Promise<void> {
  const sends: Send[] = [];
  const host = hostWithSink(path, sends);
  try {
    const epoch = await claim(host, journal);
    assertEquals(await Deno.stdin.read(new Uint8Array(1)), null, "parent releases both stdin barriers");
    const result = await propose(host, {
      journal,
      epoch,
      key: [{ name: journal }, { name: "send" }],
      tool,
      input,
    });
    await host.drain();
    console.log(JSON.stringify({ status: result.status, sends }));
  } finally {
    host.closeDatabase();
  }
}

async function waitForBothClaims(db: TestDb): Promise<void> {
  const query = db.sql.prepare("SELECT count(*) AS held FROM journals WHERE holder IS NOT NULL");
  const deadline = performance.now() + 5_000;
  while (query.get()?.held !== 2) {
    assert(performance.now() < deadline, "both cap workers must claim before either proposes");
    await delay(10);
  }
}

async function racingCap(): Promise<void> {
  const db = await tempDb();
  const stop = new AbortController();
  const workers: { child: Deno.ChildProcess; output: Promise<Deno.CommandOutput> }[] = [];
  try {
    for (const journal of ["cap-first", "cap-second"]) {
      await db.host.createBead({
        journal,
        subject: "shared-subject",
        effects: { [tool.name]: { perSubject: { max: 1, windowMs: 60_000 } } },
      });
      const child = new Deno.Command(Deno.execPath(), {
        args: [
          "run",
          "--cached-only",
          "--allow-read",
          "--allow-write",
          new URL(import.meta.url).pathname,
          db.path,
          journal,
        ],
        stdin: "piped",
        stdout: "piped",
        stderr: "piped",
        signal: stop.signal,
      }).spawn();
      workers.push({ child, output: child.output() });
    }
    await waitForBothClaims(db);
    await Promise.all(workers.map(({ child }) => child.stdin.close()));
    const results = await Promise.all(workers.map(async ({ output }) => {
      const result = await output;
      assertEquals(result.code, 0, new TextDecoder().decode(result.stderr));
      return JSON.parse(new TextDecoder().decode(result.stdout)) as { status: string; sends: Send[] };
    }));
    assertEquals(results.map(({ status }) => status).sort(), ["done", "refused"]);
    assertEquals(results.flatMap(({ sends }) => sends), [{ binding: tool.binding, input }]);
  } finally {
    stop.abort();
    await Promise.allSettled(workers.map(({ output }) => output));
    await db.close();
  }
}

if (import.meta.main) {
  const [path, journal] = Deno.args;
  await capWorker(path, journal);
} else {
  spike(8, "changing input or binding after approval refuses the effect", changedApproval, {
    blocked: ledgerBlocked,
  });
  spike(8, "two workers racing on one cap cannot both pass", racingCap, { blocked: ledgerBlocked });
  spike(8, "two workers racing on one running total cannot both pass", async () => {
    throw new Error(totalBlocked);
  }, { blocked: totalBlocked });
}
