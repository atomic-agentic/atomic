import { setTimeout as delay } from "node:timers/promises";
import {
  type Epoch,
  type FoldResult,
  type Host,
  HostError,
  type JournalId,
  type Json,
  type Key,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";

export interface Step {
  journal: JournalId;
  name: string;
}

export interface Computation {
  step: Step;
  epoch: Epoch;
  foldHead: number;
  value: number;
  computedAt: number;
}

interface AgentOptions {
  ttlMs: number;
  onCompute?: (computation: Computation) => void;
}

const snapshotEvery = 9;

export function makePlan(journal: JournalId, stepCount = 40): Step[] {
  return Array.from({ length: stepCount }, (_, index) => ({ journal, name: `step-${index + 1}` }));
}

export function readKey({ journal, name }: Step): Key {
  return [{ name: journal }, { name }];
}

function stepValue(step: Step): number {
  let hash = 0;
  for (const character of encodeKey(readKey(step))) {
    hash = (Math.imul(hash, 31) + character.codePointAt(0)!) >>> 0;
  }
  return (hash % 97) + 1;
}

export function expectedState(plan: readonly Step[]) {
  return { total: plan.reduce((total, step) => total + stepValue(step), 0), completed: plan.length };
}

function field(payload: Json, name: string): Json {
  if (
    payload === null || typeof payload !== "object" || Array.isArray(payload) || !Object.hasOwn(payload, name)
  ) {
    throw new Error(`Missing scripted payload field ${name}`);
  }
  return payload[name];
}

function integer(value: Json): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new Error(`Invalid scripted numeric value ${JSON.stringify(value)}`);
  }
  return value;
}

export function foldState({ journal, snapshot, entries }: FoldResult) {
  const state = snapshot
    ? {
      total: integer(field(snapshot.state, "total")),
      completed: integer(field(snapshot.state, "completed")),
    }
    : { total: 0, completed: 0 };
  for (const entry of entries) {
    if (entry.kind !== "delivery") continue;
    const sets = field(entry.payload, "sets");
    if (!Array.isArray(sets)) throw new Error(`Invalid state sets in delivery ${entry.seq}`);
    for (const set of sets) {
      const key = field(set, "key");
      const name = Array.isArray(key) && key.length === 3 && field(key[0], "name") === journal &&
        field(key[1], "name") === "state" && field(key[2], "name");
      if (name !== "total" && name !== "completed") {
        throw new Error(`Unknown state key in delivery ${entry.seq}: ${JSON.stringify(key)}`);
      }
      state[name] = integer(field(set, "value"));
    }
  }
  return state;
}

export async function runAgent(
  host: Host,
  journal: JournalId,
  epoch: Epoch,
  plan: readonly Step[],
  { ttlMs, onCompute }: AgentOptions = { ttlMs: 250 },
): Promise<void> {
  for (;;) {
    await host.heartbeat({ journal, epoch, ttlMs });
    const fold = await host.fold({ journal });
    if (fold.epoch !== epoch) throw new HostError("stale-epoch", `Lost epoch ${epoch} for ${journal}`);
    const state = foldState(fold);

    // Completed steps form a prefix. The snapshot covers their reads and their delivered state.
    // If a crash interrupted a checkpoint, the next holder can write it from the recovered fold.
    if (state.completed > 0 && state.completed % snapshotEvery === 0) {
      const lastDelivery = fold.entries.findLast((entry) => entry.kind === "delivery");
      if (lastDelivery) await host.snapshot({ journal, epoch, upTo: lastDelivery.seq, state });
    }
    if (state.completed === plan.length) {
      await host.close({ journal, epoch, status: "done", result: state });
      return;
    }
    const step = plan[state.completed];
    if (step?.journal !== journal) throw new Error(`Invalid scripted step ${state.completed} for ${journal}`);
    const key = readKey(step);
    const encodedKey = encodeKey(key);
    let read = fold.entries.find((entry) => entry.kind === "read" && encodeKey(entry.key) === encodedKey);
    if (!read) {
      const value = stepValue(step);
      onCompute?.({ step, epoch, foldHead: fold.head, value, computedAt: Date.now() });
      await delay(90);
      const appended = await host.append({
        journal,
        epoch,
        entries: [{ kind: "read", key, payload: { value } }],
      });
      read = appended.entries[0].entry;
    }

    const sets = [
      {
        key: [{ name: journal }, { name: "state" }, { name: "total" }],
        value: state.total + integer(field(read.payload, "value")),
      },
      { key: [{ name: journal }, { name: "state" }, { name: "completed" }], value: state.completed + 1 },
    ];
    await delay(12);
    await host.append({
      journal,
      epoch,
      entries: [{ kind: "delivery", key, answers: read.seq, payload: { sets } }],
    });
  }
}
