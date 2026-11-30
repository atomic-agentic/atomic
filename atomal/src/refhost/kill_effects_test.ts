import { assert, assertEquals } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { inputHash } from "../canonical.ts";
import type { FoldResult, JournalEntry, Json, LedgerRow, OutcomePayload, ProposalPayload } from "../host.ts";
import { encodeKey } from "../keys.ts";
import { openReferenceHost, type ReferenceHost } from "./sqlite_host.ts";
import { effectLeaseMs, effectPlan, sinkName } from "./testing/effect_agent.ts";
import { openFakeSink } from "./testing/fake_sink.ts";
import { type Child, kill, waitForExit, withWorkers } from "./testing/kill_worker.ts";

const workerPath = fileURLToPath(new URL("./testing/effect_kill_worker.ts", import.meta.url));

function setting(variable: string, fallback: number, min: number, max: number): number {
  if (Deno.permissions.querySync({ name: "env", variable }).state !== "granted") return fallback;
  const raw = Deno.env.get(variable);
  if (raw === undefined) return fallback;
  const value = Number(raw);
  assert(
    raw.trim() !== "" && Number.isInteger(value) && value >= min && value <= max,
    `Invalid ${variable}: ${raw}`,
  );
  return value;
}

function random(seed: number): () => number {
  return () => {
    seed = (seed + 0x6d2b79f5) >>> 0;
    let bits = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    bits ^= bits + Math.imul(bits ^ (bits >>> 7), 61 | bits);
    return ((bits ^ (bits >>> 14)) >>> 0) / 2 ** 32;
  };
}

function observe(db: DatabaseSync) {
  db.exec(`
    CREATE TABLE outcome_epoch_audit (seq INTEGER, epoch INTEGER);
    CREATE TRIGGER audit_outcome_epoch AFTER INSERT ON entries WHEN NEW.kind = 'outcome'
    BEGIN
      INSERT INTO outcome_epoch_audit SELECT NEW.seq, epoch FROM journals WHERE id = NEW.journal;
    END;
    CREATE TABLE reclaim_audit (journal TEXT, epoch INTEGER, previous_worker TEXT, worker TEXT);
    CREATE TRIGGER audit_reclaim AFTER UPDATE OF epoch ON journals WHEN OLD.holder IS NOT NULL
    BEGIN
      INSERT INTO reclaim_audit VALUES (NEW.id, NEW.epoch, OLD.holder, NEW.holder);
    END;
    CREATE TABLE effect_stage_audit (journal TEXT, key TEXT, operation_id TEXT, stage TEXT, epoch INTEGER,
      dispatch_epoch INTEGER, outcome_id TEXT);
    CREATE TRIGGER audit_effect_stage AFTER UPDATE OF stage, dispatch_epoch ON effect_requests
    BEGIN
      INSERT INTO effect_stage_audit
        SELECT NEW.journal, NEW.key, NEW.operation_id, NEW.stage, epoch, NEW.dispatch_epoch, NEW.outcome_id
        FROM journals WHERE id = NEW.journal;
    END;
    CREATE TABLE replay_audit (journal TEXT, key TEXT, operation_id TEXT, worker TEXT, epoch INTEGER);
    CREATE TABLE reconcile_audit (operation_id TEXT, worker TEXT, found INTEGER);
  `);
}

function checkEpochs(db: DatabaseSync, { entries, epoch, journal }: FoldResult) {
  const atInsert = db.prepare("SELECT epoch FROM outcome_epoch_audit WHERE seq = ?");
  let lastSeq = 0;
  let lastEpoch = 0;
  for (const entry of entries) {
    const label = `${journal} ${entry.kind} at seq ${entry.seq}`;
    assert(entry.seq > lastSeq, `${label} follows seq ${lastSeq}`);
    assert(entry.epoch >= lastEpoch && entry.epoch <= epoch, `${label} has epoch ${entry.epoch}`);
    if (entry.kind === "outcome") {
      assertEquals(atInsert.all(entry.seq), [{ epoch: entry.epoch }], `Epoch in force for ${label}`);
    }
    lastSeq = entry.seq;
    lastEpoch = entry.epoch;
  }
}

interface Workload {
  journal: string;
  dedupesById: boolean;
  killDelays: number[];
  scopeCount: number;
}

async function checkJournal(
  db: DatabaseSync,
  host: ReferenceHost,
  sink: ReturnType<typeof openFakeSink>,
  { journal, dedupesById, scopeCount }: Workload,
  operationIds: Set<string>,
) {
  const folded = await host.fold({ journal, after: 0 });
  checkEpochs(db, folded);
  const entries = new Map<string, JournalEntry[]>();
  for (const entry of folded.entries) {
    const key = encodeKey(entry.key);
    const records = entries.get(key);
    if (records) records.push(entry);
    else entries.set(key, [entry]);
  }

  const reconciled = db.prepare("SELECT found FROM reconcile_audit WHERE operation_id = ?");
  const replays = db.prepare(
    "SELECT operation_id, epoch, worker FROM replay_audit WHERE journal = ? AND key = ?",
  );
  const reclaim = db.prepare("SELECT worker FROM reclaim_audit WHERE journal = ? AND epoch = ?");
  const finished = db.prepare(`SELECT outcome_id, stage FROM effect_stage_audit
    WHERE operation_id = ? AND outcome_id IS NOT NULL`);
  const ledger: LedgerRow[] = [];
  const observed: Record<string, Json> = {};
  const counts = { done: 0, unknown: 0, deliveries: 0, replayed: 0, recovered: 0 };
  let lastScopeOutcome = 0;
  for (const scope of effectPlan(journal, scopeCount)) {
    let scopeOutcome = lastScopeOutcome;
    for (const { key, input } of scope) {
      const encoded = encodeKey(key);
      const records = entries.get(encoded);
      assert(records, `Missing proposal and outcome for ${encoded}`);
      assertEquals(records.map(({ kind }) => kind), ["proposal", "outcome"], encoded);
      const [proposal, outcome] = records;
      assert(proposal.seq > lastScopeOutcome, `${encoded} started before the previous scope finished`);
      scopeOutcome = Math.max(scopeOutcome, outcome.seq);

      const { operationId, tool, inputHash: hash } = proposal.payload as unknown as ProposalPayload;
      assert(
        typeof operationId === "string" && operationId.length > 0,
        `Missing operation ID for ${encoded}`,
      );
      assert(!operationIds.has(operationId), `Reused operation ID ${operationId} for ${encoded}`);
      operationIds.add(operationId);
      const label = `${encoded} operation=${operationId}`;
      assertEquals(tool, { name: sinkName(dedupesById), binding: journal }, label);
      assertEquals(hash, await inputHash(input), label);

      const { status, value, reason, outcomeId } = outcome.payload as unknown as OutcomePayload;
      assert(typeof outcomeId === "string" && outcomeId.length > 0, `Missing outcome ID for ${label}`);
      assertEquals(finished.all(operationId), [{ outcome_id: outcomeId, stage: status }], label);
      const count = sink.count(operationId);
      assert(count <= 1, `${label} was delivered ${count} times`);
      if (dedupesById) assertEquals(status, "done", label);
      if (status === "done") {
        assertEquals(count, 1, label);
        assertEquals(value, input, label);
      } else {
        assertEquals(status, "unknown", label);
        assertEquals(reason, "Effect delivery could not be confirmed", label);
        if (count === 0) {
          assert(
            reconciled.all(operationId).some(({ found }) => found === 0),
            `Missing failed lookup for ${label}`,
          );
        }
      }
      counts[status === "done" ? "done" : "unknown"]++;
      counts.deliveries += count;
      if (outcome.epoch > proposal.epoch) counts.recovered++;
      for (const replay of replays.all(journal, encoded)) {
        assertEquals(replay.operation_id, operationId, label);
        assert(
          typeof replay.epoch === "number" && replay.epoch > proposal.epoch,
          `Unexpected replay of ${label}`,
        );
        assertEquals(reclaim.all(journal, replay.epoch), [{ worker: replay.worker }], label);
        counts.replayed++;
      }
      ledger.push({
        journal,
        key,
        tool,
        inputHash: hash,
        operationId,
        stage: status === "done" ? "done" : "unknown",
      });
      observed[encoded] = { operationId, outcome: outcome.payload };
      entries.delete(encoded);
    }
    lastScopeOutcome = scopeOutcome;
  }
  assertEquals([...entries.keys()], [], `Unexpected effect keys in ${journal}`);
  assertEquals(await host.ledger(journal), ledger, `Ledger reconstructed from ${journal}`);

  const closed = db.prepare("SELECT status, close_result FROM journals WHERE id = ?").get(journal);
  assert(closed && typeof closed.close_result === "string", `Missing closing result for ${journal}`);
  assertEquals(closed.status, "closed", journal);
  assertEquals(JSON.parse(closed.close_result), { status: "done", result: observed }, journal);
  return counts;
}

Deno.test("random SIGKILLs recover reference host effects without duplicate deliveries", async () => {
  const seed = setting("ATOMAL_KILL_SEED", 0x6b696c6c, 0, 0xffffffff);
  const targetKills = setting("ATOMAL_KILLS", 25, 1, 1_000);
  const next = random(seed);
  const workload: Workload[] = Array.from({ length: 4 }, (_, index) => ({
    journal: `effects-${index + 1}`,
    dedupesById: index % 2 === 0,
    killDelays: [],
    scopeCount: Math.ceil(targetKills / 4) + 5,
  }));
  const offset = Math.floor(next() * workload.length);
  for (let index = 0; index < targetKills; index++) {
    workload[(offset + index) % workload.length].killDelays.push(20 + Math.floor(next() * 46));
  }
  console.log(`random effect kill seed=${seed} targetKills=${targetKills}`);
  const started = performance.now();
  const timeoutMs = 15_000 + Math.ceil(targetKills / workload.length) * (effectLeaseMs + 500);

  await withWorkers("random-effect-kill-", timeoutMs, async ({ dir, path, signal }) => {
    const sinkPath = `${dir}/sink.db`;
    const sink = openFakeSink(sinkPath, { name: "inspect", dedupesById: false });
    const children: Child[] = [];
    const killed = new Set<string>();
    try {
      const host = openReferenceHost({ path });
      try {
        using db = new DatabaseSync(path);
        db.exec("PRAGMA busy_timeout = 5000");
        observe(db);
        for (const { journal, dedupesById } of workload) {
          await host.createBead({ journal, effects: { [sinkName(dedupesById)]: { perScope: 2 } } });
        }

        const stop = new AbortController();
        const running = AbortSignal.any([signal, stop.signal]);
        const lease = db.prepare("SELECT lease_until FROM journals WHERE id = ?");

        function spawn({ journal, dedupesById, scopeCount }: Workload): Child {
          running.throwIfAborted();
          const name = `${journal}-worker-${children.length + 1}`;
          const process = new Deno.Command(Deno.execPath(), {
            args: [
              "run",
              "--cached-only",
              "--allow-read",
              "--allow-write",
              workerPath,
              path,
              sinkPath,
              journal,
              name,
              String(dedupesById),
              String(scopeCount),
            ],
            stderr: "inherit",
            stdout: "inherit",
          }).spawn();
          const child: Child = { name, process, exit: process.status };
          child.exit = child.exit.then((status) => child.status = status);
          children.push(child);
          return child;
        }

        async function exercise(plan: Workload) {
          for (const waitMs of plan.killDelays) {
            const victim = spawn(plan);
            await delay(waitMs, undefined, { signal: running });
            kill(victim);
            const [status] = await waitForExit([victim], running);
            assertEquals(status.signal, "SIGKILL", `${victim.name} exit status: ${JSON.stringify(status)}`);
            killed.add(victim.name);

            // Start the next timed worker after the dead holder's real lease expires.
            const claim = lease.get(plan.journal);
            assert(claim, `Missing journal ${plan.journal}`);
            if (claim.lease_until !== null) {
              assert(typeof claim.lease_until === "number", `Invalid lease for ${plan.journal}`);
              await delay(Math.max(0, claim.lease_until - Date.now()), undefined, { signal: running });
            }
          }
          const survivor = spawn(plan);
          const [status] = await waitForExit([survivor], running);
          assert(status.success, `${survivor.name} failed: ${JSON.stringify(status)}`);
        }

        try {
          await Promise.allSettled(
            workload.map((plan) => exercise(plan).catch((error) => stop.abort(error))),
          );
          running.throwIfAborted();
          assertEquals(killed.size, targetKills);
          const reclaims = db.prepare("SELECT * FROM reclaim_audit").all();
          assert(reclaims.length > 0, "No journal reclaimed after SIGKILL");
          for (const { previous_worker, worker, journal, epoch } of reclaims) {
            assert(
              typeof previous_worker === "string" && killed.has(previous_worker) &&
                worker !== previous_worker,
              `Unexpected reclaim of ${journal} at epoch ${epoch}: ${previous_worker} -> ${worker}`,
            );
          }
          const operationIds = new Set<string>();
          const results = new Map<
            boolean,
            { done: number; unknown: number; replayed: number; recovered: number }
          >();
          let deliveries = 0;
          for (const plan of workload) {
            const counts = await checkJournal(db, host, sink, plan, operationIds);
            const totals = results.get(plan.dedupesById) ??
              { done: 0, unknown: 0, replayed: 0, recovered: 0 };
            totals.done += counts.done;
            totals.unknown += counts.unknown;
            totals.replayed += counts.replayed;
            totals.recovered += counts.recovered;
            results.set(plan.dedupesById, totals);
            deliveries += counts.deliveries;
          }
          assertEquals(sink.total(), deliveries, "Sink contains deliveries outside the journal plans");
          for (const [dedupesById, { replayed, recovered }] of results) {
            if (targetKills >= 25) {
              assert(replayed > 0 && recovered > 0, `No replay and recovery for ${sinkName(dedupesById)}`);
            }
          }
          const deduping = results.get(true)!;
          const reconciling = results.get(false)!;
          console.log(
            `random effect kill seed=${seed} kills=${killed.size} reclaims=${reclaims.length} ` +
              `dedupingDone=${deduping.done} dedupingUnknown=${deduping.unknown} ` +
              `reconcilingDone=${reconciling.done} reconcilingUnknown=${reconciling.unknown} ` +
              `replays=${deduping.replayed + reconciling.replayed} ` +
              `wallMs=${Math.round(performance.now() - started)}`,
          );
        } catch (error) {
          const pending = db.prepare(`SELECT * FROM effect_stage_audit WHERE operation_id IN (
            SELECT operation_id FROM effect_requests WHERE outcome_id IS NULL) ORDER BY rowid`).all();
          const stages = db.prepare(
            "SELECT * FROM effect_stage_audit WHERE journal = ? ORDER BY rowid DESC LIMIT 12",
          );
          console.error(JSON.stringify({
            seed,
            reclaims: db.prepare("SELECT * FROM reclaim_audit ORDER BY rowid").all(),
            pending,
            recentStages: workload.flatMap(({ journal }) => stages.all(journal).reverse()),
          }));
          throw error;
        }
      } finally {
        host.closeDatabase();
      }
    } finally {
      try {
        const exits = await Promise.allSettled(children.map(async (child) => {
          kill(child);
          await child.exit;
        }));
        const failures = exits.filter((exit) => exit.status === "rejected");
        if (failures.length) {
          throw new AggregateError(failures.map(({ reason }) => reason), "Effect worker cleanup failed");
        }
      } finally {
        sink.close();
      }
    }
  });
});
