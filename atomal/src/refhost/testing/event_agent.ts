import { setTimeout as delay } from "node:timers/promises";
import {
  type DeliveryPayload,
  type Epoch,
  type Host,
  HostError,
  type JournalEntry,
  type Json,
  type Key,
  type ReadPayload,
  type SignalPayload,
  type TimerResult,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { readKey, type Step } from "./scripted_agent.ts";

export const channel = "events";
export const channels = { [channel]: { from: ["poster"] } };

export type EventStep =
  & Step
  & (
    | { kind: "sleep"; durationMs: number }
    | { kind: "signal"; count: number }
    | { kind: "read"; value: number }
  );

export interface TimerObservation extends TimerResult {
  journal: string;
  key: Key;
  epoch: Epoch;
}

interface AgentOptions {
  ttlMs: number;
  stopped: () => boolean;
  onTimer: (observation: TimerObservation) => void;
}

export async function retryLocked<T>(operation: () => T | Promise<T>): Promise<T> {
  const deadline = performance.now() + 20_000;
  for (let pause = 4;; pause = Math.min(pause * 2, 40)) {
    try {
      return await operation();
    } catch (error) {
      if (
        !(error instanceof HostError && error.code === "unavailable" &&
          error.message === "SQLite transaction failed: Error: database is locked") ||
        performance.now() >= deadline
      ) throw error;
      // The host rolled back the rejected transaction. Stagger competing processes' retries.
      await delay(pause + Math.random() * pause);
    }
  }
}

export function eventPlan(journal: string, count: number, earlyReader: boolean): EventStep[] {
  const reader: EventStep = { journal, kind: "signal", name: "signal-1", count };
  return [
    { journal, kind: "sleep", name: "sleep-1", durationMs: 150 },
    ...(earlyReader ? [reader] : []),
    { journal, kind: "read", name: "read-1", value: 11 },
    { journal, kind: "sleep", name: "sleep-2", durationMs: 210 },
    { journal, kind: "sleep", name: "sleep-3", durationMs: 120 },
    ...(earlyReader ? [] : [reader]),
    { journal, kind: "sleep", name: "sleep-4", durationMs: 170 },
    { journal, kind: "read", name: "read-2", value: 23 },
    { journal, kind: "signal", name: "signal-2", count },
    { journal, kind: "read", name: "read-3", value: 37 },
  ];
}

export function longSleep(journal: string): EventStep {
  return { journal, kind: "sleep", name: "long-sleep", durationMs: 600_000 };
}

export function eventKey(step: EventStep): Key {
  const scope = readKey(step);
  return step.kind === "signal" ? [...scope, { name: channel }] : scope;
}

function forStep(entries: JournalEntry[], step: EventStep) {
  const key = encodeKey(eventKey(step));
  return entries.filter((entry) => encodeKey(entry.key) === key);
}

function recordedValue(step: EventStep, entries: JournalEntry[]): Json | undefined {
  const recorded = forStep(entries, step);
  switch (step.kind) {
    case "sleep":
      return recorded.some(({ kind }) => kind === "timer") ? true : undefined;
    case "signal": {
      const messages = recorded.filter(({ kind }) => kind === "signal")
        .flatMap(({ payload }) => (payload as unknown as SignalPayload).messages);
      return messages.length >= step.count ? messages : undefined;
    }
    case "read": {
      const delivery = recorded.find(({ kind }) => kind === "delivery");
      if (!delivery) return undefined;
      return (delivery.payload as unknown as DeliveryPayload).sets[0].value;
    }
  }
}

export function foldEventState(plan: EventStep[], entries: JournalEntry[]): Record<string, Json> {
  const state: Record<string, Json> = {};
  for (const step of plan) {
    const value = recordedValue(step, entries);
    if (value === undefined) break;
    state[step.name] = value;
  }
  return state;
}

export async function runEventAgent(
  host: Host,
  journal: string,
  epoch: Epoch,
  plan: EventStep[],
  { ttlMs, stopped, onTimer }: AgentOptions,
) {
  let head = 0;
  const entries: JournalEntry[] = [];
  let renewAt = 0;
  async function heartbeat() {
    const { leaseUntil } = await retryLocked(() => host.heartbeat({ journal, epoch, ttlMs }));
    renewAt = leaseUntil - ttlMs / 2;
  }
  async function fold(waitMs?: number) {
    const result = await retryLocked(() => host.fold({ journal, after: head, waitMs }));
    if (result.epoch !== epoch) throw new HostError("stale-epoch", `Lost epoch ${epoch} for ${journal}`);
    entries.push(...result.entries);
    head = result.head;
  }

  await fold();
  for (const step of plan) {
    if (stopped()) return;
    await heartbeat();
    if (recordedValue(step, entries) !== undefined) continue;

    const key = eventKey(step);
    switch (step.kind) {
      case "sleep": {
        const result = await retryLocked(() =>
          host.setTimer({ journal, epoch, key, durationMs: step.durationMs })
        );
        onTimer({ journal, key, epoch, ...result });
        break;
      }
      case "signal":
        await retryLocked(() => host.readSignals({ journal, epoch, key, channel }));
        break;
      case "read": {
        let read = forStep(entries, step).find(({ kind }) => kind === "read");
        if (!read) {
          await delay(35);
          const appended = await retryLocked(() =>
            host.append({
              journal,
              epoch,
              entries: [{ kind: "read", key, payload: { value: step.value } }],
            })
          );
          read = appended.entries[0].entry;
        }
        await delay(12);
        await retryLocked(() =>
          host.append({
            journal,
            epoch,
            entries: [{
              kind: "delivery",
              key,
              answers: read.seq,
              payload: {
                sets: [{
                  key: [{ name: journal }, { name: step.name }, { name: "value" }],
                  value: (read.payload as unknown as ReadPayload).value,
                }],
              },
            }],
          })
        );
        break;
      }
    }

    do {
      if (stopped()) return;
      await fold(Math.min(40, ttlMs / 4));
      if (Date.now() >= renewAt) await heartbeat();
    } while (recordedValue(step, entries) === undefined);
  }
  const result = foldEventState(plan, entries);
  await retryLocked(() => host.close({ journal, epoch, status: "done", result }));
}
