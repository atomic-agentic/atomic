// SPDX-License-Identifier: Apache-2.0
//
// The Decisions screen's records, as the console's read API gives them:
// `GET /api/v0/gates?all=true`, in the shape `atomic gates list --json --all`
// prints, and `GET /api/v0/parks`, in the shape `atomic parks list --json`
// prints. Everything here is text the page shows as text.

import type { Gate, Resolution } from './atomic.ts';
import { clock, remaining } from './format.ts';

/** A run parked on a cap, as `atomic parks list --json` prints it. */
export interface Park {
  /** `<run>:<position of the parked turn>` */
  id: string;
  run: string;
  /** The operation that parked, such as `draft.park`. */
  step: string;
  reason: string;
  /** The allowance that had no room, when the refusal named one. */
  scope?: string | null;
  project?: string | null;
  parked_at: number;
}

export type Waiting =
  | { kind: 'approval'; id: string; title: string; run: string; step: string; gate: Gate }
  | { kind: 'question'; id: string; title: string; run: string; step: string; gate: Gate }
  | { kind: 'park'; id: string; title: string; run: string; step: string; park: Park };

export interface DecisionView {
  /** What waits for a person: open gates, then parks, oldest first. */
  waiting: Waiting[];
  /** Gates resolved, newest first. */
  history: Gate[];
}

/** The queue and the history from what the API answered. */
export function decisionView(gates: Gate[], parks: Park[]): DecisionView {
  const open = gates
    .filter((gate) => gate.resolution === null)
    .sort((a, b) => a.opened_at - b.opened_at || a.id.localeCompare(b.id))
    .map((gate): Waiting => ({
      kind: gate.question === undefined ? 'approval' : 'question',
      id: gate.id,
      title: gate.title,
      run: gate.run,
      step: gate.step,
      gate,
    }));
  const parked = [...parks]
    .sort((a, b) => a.parked_at - b.parked_at || a.id.localeCompare(b.id))
    .map((park): Waiting => ({
      kind: 'park',
      id: park.id,
      title: park.reason,
      run: park.run,
      step: park.step,
      park,
    }));
  const history = gates
    .filter((gate) => gate.resolution !== null)
    .sort((a, b) => resolvedAt(b) - resolvedAt(a) || a.id.localeCompare(b.id));
  return { waiting: [...open, ...parked], history };
}

function resolvedAt(gate: Gate): number {
  const r = gate.resolution;
  if (r === null) return 0;
  if ('decided' in r) return r.decided.at;
  if ('expired' in r) return r.expired.at;
  return r.defaulted.at;
}

/** A value for a person: a string as itself, anything else as JSON. */
export function valueText(value: unknown): string {
  if (typeof value === 'string') return value;
  return JSON.stringify(value, null, 2) ?? 'null';
}

/** How a gate was resolved, for a person. */
export function resolutionText(resolution: Resolution | null): string {
  if (resolution === null) return 'Waiting';
  if ('decided' in resolution) {
    const { verdict, by, answer, comment, at } = resolution.decided;
    const what = answer !== undefined ? `Answered ${valueText(answer)}` : verdict === 'approve' ? 'Approved' : 'Rejected';
    return `${what} by ${by} at ${clock(at)} UTC${comment ? `: ${comment}` : ''}`;
  }
  if ('expired' in resolution) {
    return `Expired at ${clock(resolution.expired.at)} UTC, so it ${resolution.expired.on_timeout === 'reject' ? 'rejected' : 'took its default'}`;
  }
  return `Silence selected ${valueText(resolution.defaulted.answer)} at ${clock(resolution.defaulted.at)} UTC`;
}

/** A gate's deadline, for a person, `now` being the time it is read. */
export function deadlineText(gate: Gate, now: number): string {
  if (gate.deadline === null) return 'No deadline';
  const does = gate.on_timeout === 'reject' ? 'rejects' : 'takes its default';
  if (gate.deadline <= now) return `Deadline passed at ${clock(gate.deadline)} UTC; it ${does}`;
  return `${remaining(gate.deadline - now)} left, then it ${does}`;
}

/** The choices of a question gate whose answer is one of a list, or null. */
export function choices(gate: Gate): unknown[] | null {
  const schema = gate.question?.answer;
  if (schema && typeof schema === 'object' && 'enum' in schema && Array.isArray((schema as { enum: unknown }).enum)) {
    return (schema as { enum: unknown[] }).enum;
  }
  return null;
}

/** What the detail panel shows. */
export type Shown =
  | { state: 'item'; item: Waiting }
  | { state: 'gone'; id: string }
  | { state: 'nothing' };

/**
 * The item the detail panel shows: the one the address names (`?item=`), or
 * else the one pinned when the screen first showed it, or else, the first
 * time, the first that waits, which the caller then pins. One that no
 * longer waits, decided or expired elsewhere, is said to be gone: the panel
 * never moves to another item by itself, so a decision is always on what the
 * person read.
 */
export function shown(view: DecisionView, named: string | null, pinned: string | null): Shown {
  const wanted = named ?? pinned;
  if (wanted !== null) {
    const item = view.waiting.find((each) => each.id === wanted);
    return item ? { state: 'item', item } : { state: 'gone', id: wanted };
  }
  const first = view.waiting[0];
  return first ? { state: 'item', item: first } : { state: 'nothing' };
}
