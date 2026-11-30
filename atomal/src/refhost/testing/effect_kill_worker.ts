import { assertEquals } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import type { EffectTool } from "../../host.ts";
import { openReferenceHost } from "../sqlite_host.ts";
import { effectLeaseMs, runEffectAgent, sinkName } from "./effect_agent.ts";
import { retryLocked } from "./event_agent.ts";
import { openFakeSink } from "./fake_sink.ts";

async function work(
  path: string,
  sinkPath: string,
  journal: string,
  worker: string,
  dedupesById: boolean,
  scopeCount: number,
) {
  using audit = new DatabaseSync(path);
  audit.exec("PRAGMA busy_timeout = 5000");
  const replay = audit.prepare("INSERT INTO replay_audit VALUES (?, ?, ?, ?, ?)");
  const reconcile = audit.prepare("INSERT INTO reconcile_audit VALUES (?, ?, ?)");

  const sinks: ReturnType<typeof openFakeSink>[] = [];
  try {
    // A host tick may recover another journal's work. Both tool names need their own sink behavior.
    const tools = [dedupesById, !dedupesById].map((dedupesById): EffectTool => {
      const sink = openFakeSink(sinkPath, { name: sinkName(dedupesById), dedupesById, reconcile: true });
      sinks.push(sink);
      return {
        ...sink,
        async send(operationId, binding, input) {
          const send = (input as { send: number }).send;
          // One call can be killed before delivery while the other has delivered and awaits its receipt.
          await delay(send === 0 ? 5 : 80);
          const value = await sink.send(operationId, binding, input);
          await delay(send === 0 ? 80 : 5);
          return value;
        },
        async reconcile(operationId, binding) {
          const result = await sink.reconcile!(operationId, binding);
          reconcile.run(operationId, worker, Number(result.found));
          return result;
        },
      };
    });

    const host = await retryLocked(() => openReferenceHost({ path, tools }));
    try {
      while (true) {
        // Fold as part of reclaim before advancing the epoch. A fold after the claim can tick away
        // the pending outcome before the agent gets to replay its proposal.
        const initial = await retryLocked(() => host.fold({ journal, after: 0 }));
        const claim = await retryLocked(() => host.claim({ journal, worker, ttlMs: effectLeaseMs }));
        if (claim.status === "closed") break;
        if (claim.status === "busy") {
          await delay(Math.max(5, claim.leaseUntil - Date.now()));
          continue;
        }
        assertEquals(claim.epoch, initial.epoch + 1, `Claim after folding ${journal}`);
        await runEffectAgent(
          host,
          initial,
          claim.epoch,
          sinkName(dedupesById),
          scopeCount,
          (key, operationId) => {
            replay.run(journal, key, operationId, worker, claim.epoch);
          },
        );
        break;
      }
      await host.drain();
    } finally {
      host.closeDatabase();
    }
  } finally {
    for (const sink of sinks) sink.close();
  }
}

if (import.meta.main) {
  const [path, sinkPath, journal, worker, dedupesById, scopeCount] = Deno.args;
  if (!path || !sinkPath || !journal || !worker || !["true", "false"].includes(dedupesById)) {
    throw new Error("Expected host and sink paths, journal, worker, sink mode and scope count");
  }
  const count = Number(scopeCount);
  if (!Number.isSafeInteger(count) || count < 1) throw new Error(`Invalid effect scope count: ${scopeCount}`);
  await work(path, sinkPath, journal, worker, dedupesById === "true", count);
}
