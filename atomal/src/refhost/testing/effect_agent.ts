import { assert, assertEquals } from "@std/assert";
import type { Epoch, FoldResult, Host, JournalEntry, Json, Key, ProposalPayload } from "../../host.ts";
import { HostError } from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { retryLocked } from "./event_agent.ts";

export const effectLeaseMs = 2_000;

export const sinkName = (dedupesById: boolean) => dedupesById ? "deduping-sink" : "reconciling-sink";

interface EffectProposal {
  key: Key;
  input: { scope: number; send: number };
}

export function effectPlan(journal: string, scopeCount: number): EffectProposal[][] {
  return Array.from(
    { length: scopeCount },
    (_, scope) =>
      Array.from({ length: scope % 2 === 0 ? 2 : 1 }, (_, send) => ({
        key: [{ name: journal }, { name: "step", id: String(scope) }, { name: "send", id: String(send) }],
        input: { scope, send },
      })),
  );
}

export async function runEffectAgent(
  host: Host,
  initial: FoldResult,
  epoch: Epoch,
  toolName: string,
  scopeCount: number,
  onReplay: (key: string, operationId: string) => void,
) {
  const { journal } = initial;
  const plan = effectPlan(journal, scopeCount);
  const proposals = new Map<string, string>();
  const outcomes = new Map<string, Json>();
  const observed: Record<string, Json> = {};
  let head = initial.head;
  let renewAt = 0;

  function record(entries: JournalEntry[]) {
    for (const { kind, key, payload } of entries) {
      const encoded = encodeKey(key);
      if (kind === "proposal") {
        const { operationId } = payload as unknown as ProposalPayload;
        assert(
          typeof operationId === "string" && operationId.length > 0,
          `Missing operation ID for ${encoded}`,
        );
        proposals.set(encoded, operationId);
      } else if (kind === "outcome") {
        outcomes.set(encoded, payload);
      }
    }
  }

  record(initial.entries);
  for (const scope of plan) {
    const keys = scope.map(({ key }) => encodeKey(key));
    for (const [index, { key, input }] of scope.entries()) {
      const encoded = keys[index];
      if (outcomes.has(encoded)) continue;
      const existing = proposals.get(encoded);
      const result = await retryLocked(() =>
        host.propose({ journal, epoch, key, tool: { name: toolName, binding: journal }, input })
      );
      assert(result.status !== "conflict", `Conflicting proposal for ${encoded}`);
      assertEquals(result.status, existing === undefined ? "new" : "existing", encoded);
      if (existing !== undefined) {
        assertEquals(result.operationId, existing, `Replayed operation ID for ${encoded}`);
        onReplay(encoded, result.operationId);
      }
    }

    while (keys.some((key) => !outcomes.has(key))) {
      if (Date.now() >= renewAt) {
        const { leaseUntil } = await retryLocked(() =>
          host.heartbeat({ journal, epoch, ttlMs: effectLeaseMs })
        );
        renewAt = leaseUntil - effectLeaseMs / 2;
      }
      // The reference host ticks stale dispatches before reading the journal.
      const folded = await retryLocked(() => host.fold({ journal, after: head, waitMs: 50 }));
      if (folded.epoch !== epoch) throw new HostError("stale-epoch", `Lost epoch ${epoch} for ${journal}`);
      record(folded.entries);
      head = folded.head;
    }

    for (const key of keys) {
      const operationId = proposals.get(key);
      const outcome = outcomes.get(key);
      assert(operationId && outcome !== undefined, `Missing proposal or outcome for ${key}`);
      observed[key] = { operationId, outcome };
    }
  }
  await retryLocked(() => host.close({ journal, epoch, status: "done", result: observed }));
}
