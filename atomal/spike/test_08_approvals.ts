import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import type {
  EffectCap,
  Json,
  Key,
  OutcomePayload,
  ProposeRequest,
  ProposeResult,
  ToolRef,
} from "../src/host.ts";
import { encodeKey } from "../src/keys.ts";
import { openReferenceHost, type ReferenceHost } from "../src/refhost/sqlite_host.ts";
import { spike, tempDb, type TestDb } from "./harness.ts";

const tool: ToolRef = { name: "sink", binding: { channel: "approved" } };
const otherTool: ToolRef = { ...tool, name: "other-sink" };
const input = { amount: 6 };
const delivery = { tool: tool.name, binding: tool.binding, input };

interface Send {
  tool: string;
  binding: Json;
  input: Json;
}

function hostWithSink(path: string, sends: Send[]): ReferenceHost {
  return openReferenceHost({
    path,
    tools: [tool.name, otherTool.name].map((name) => ({
      name,
      dedupesById: false,
      send(_operationId, binding, input) {
        sends.push({ tool: name, binding, input });
        return Promise.resolve("sent");
      },
    })),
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
          ["changed-tool", { tool: otherTool, input }, "refused"],
          ["unchanged", { tool, input }, "done"],
        ] as const
      ) {
        await host.createBead({ journal, effects: { [tool.name]: {}, [otherTool.name]: {} } });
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
        assertEquals(
          sends.slice(before),
          expected === "done" ? [{ tool: tool.name, binding: tool.binding, input }] : [],
        );
        if (expected === "refused") {
          assertEquals(result.reason, "Approval does not match the effect", journal);
          const control = await propose(host, {
            journal,
            epoch,
            key: [{ name: journal }, { name: "without-approval" }],
            ...candidate,
          });
          assertEquals(control.status, "done", `${journal} is allowed without the mismatched approval`);
          await host.drain();
          assertEquals(sends.slice(before), [{
            tool: candidate.tool.name,
            binding: candidate.tool.binding,
            input: candidate.input,
          }]);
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
    const proposal = await host.propose({
      journal,
      epoch,
      key: [{ name: journal }, { name: "send" }],
      tool,
      input,
    });
    await host.drain();
    assert(proposal.status === "new");
    console.log(JSON.stringify({ journal, proposal, sends }));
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

interface CapResult {
  journal: string;
  proposal: Exclude<ProposeResult, { status: "conflict" }>;
  sends: Send[];
}

async function race(db: TestDb, cap: EffectCap): Promise<CapResult[]> {
  const stop = new AbortController();
  const signal = AbortSignal.any([stop.signal, AbortSignal.timeout(15_000)]);
  const workers: { child: Deno.ChildProcess; output: Promise<Deno.CommandOutput> }[] = [];
  try {
    const journals = ["cap-first", "cap-second"];
    for (const journal of journals) {
      await db.host.createBead({
        journal,
        subject: "shared-subject",
        effects: { [tool.name]: cap },
      });
    }
    for (const journal of journals) {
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
        signal,
      }).spawn();
      workers.push({ child, output: child.output() });
    }
    await waitForBothClaims(db);
    await Promise.all(workers.map(({ child }) => child.stdin.close()));
    return await Promise.all(workers.map(async ({ output }) => {
      const result = await output;
      assertEquals(result.code, 0, new TextDecoder().decode(result.stderr));
      return JSON.parse(new TextDecoder().decode(result.stdout)) as CapResult;
    }));
  } finally {
    stop.abort();
    await Promise.allSettled(workers.map(({ output }) => output));
  }
}

async function racingCap(): Promise<void> {
  const db = await tempDb();
  try {
    const results = await race(db, { perSubject: { max: 1, windowMs: 60_000 } });
    assertEquals(results.map(({ proposal }) => proposal.stage).sort(), ["intent", "refused"]);
    const outcomes = await Promise.all(
      results.map(({ journal }) => outcome(db.host, [{ name: journal }, { name: "send" }])),
    );
    assertEquals(outcomes.map(({ status }) => status).sort(), ["done", "refused"]);
    assertEquals(
      outcomes.find(({ status }) => status === "refused")?.reason,
      "Effect perSubject cap reached",
    );
    assertEquals(results.flatMap(({ sends }) => sends), [delivery]);
  } finally {
    await db.close();
  }
}

async function racingTotal(): Promise<void> {
  const db = await tempDb();
  try {
    const results = await race(db, {
      total: { field: "amount", perSubject: { approveAbove: 10, windowMs: 60_000 } },
    });
    assertEquals(results.map(({ proposal }) => proposal.stage).sort(), ["gated", "intent"]);
    const accepted = results.find(({ proposal }) => proposal.stage === "intent");
    const gated = results.find(({ proposal }) => proposal.stage === "gated");
    assert(accepted && gated && gated.proposal.gateId);
    assertEquals(accepted.sends, [delivery]);
    assertEquals(gated.sends, []);
    const acceptedKey = [{ name: accepted.journal }, { name: "send" }];
    const gatedKey = [{ name: gated.journal }, { name: "send" }];
    assertEquals((await outcome(db.host, acceptedKey)).status, "done");
    assertEquals((await db.host.fold({ journal: gated.journal })).entries.map(({ kind }) => kind), [
      "proposal",
    ]);
    const charged = db.sql.prepare(
      "SELECT journal FROM effect_requests WHERE intent_at IS NOT NULL ORDER BY journal",
    );
    assertEquals(charged.all().map(({ journal }) => journal), [accepted.journal]);

    const sends: Send[] = [];
    const host = hostWithSink(db.path, sends);
    try {
      await host.answer({ gateId: gated.proposal.gateId, status: "done", by: "operator" });
      await host.drain();
      assertEquals(sends, [delivery]);
      assertEquals((await outcome(host, gatedKey)).status, "done");
      assertEquals(
        (await host.ledger(gated.journal)).map(({ operationId, stage }) => ({ operationId, stage })),
        [{
          operationId: gated.proposal.operationId,
          stage: "done",
        }],
      );
      assertEquals(charged.all().map(({ journal }) => journal), [accepted.journal, gated.journal].sort());
    } finally {
      host.closeDatabase();
    }
  } finally {
    await db.close();
  }
}

if (import.meta.main) {
  const [path, journal] = Deno.args;
  await capWorker(path, journal);
} else {
  spike(8, "changing input, binding or tool after approval refuses the effect", changedApproval);
  spike(8, "two workers racing on one cap cannot both pass", racingCap);
  spike(8, "a shared running total gates one racing effect until operator approval", racingTotal);
}
