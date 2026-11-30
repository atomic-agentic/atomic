// SPDX-License-Identifier: Apache-2.0
//
// The Runs screens' records, as the console's read API gives them:
// `GET /api/v0/runs`, in the shape `atomic runs list --json` prints, and
// `GET /api/v0/runs/<id>`, in the shape `atomic runs show --json` prints.
// Everything here is text the page shows as text.

import type { RunRecord, StepRecord, Usage } from './atomic.ts';
import { clock, count, elapsed, usd } from './format.ts';

/** A run as `atomic runs list --json` lists it. */
export interface RunListed {
  run: string;
  workflow: string;
  status: string;
  error: string | null;
  layout: string;
  executor: string | null;
  /** When its first execution started, or null before it has one. */
  started_at: number | null;
}

/** A recorded step, with what its own calls used. */
export type StepWithUsage = StepRecord & { usage: Usage };

/** A run's document, its steps with their usage. */
export type RunShown = Omit<RunRecord, 'steps'> & { steps: StepWithUsage[] };

/** The tone a status is shown in. */
export function statusTone(status: string): 'green' | 'red' | 'blue' | 'amber' | 'neutral' {
  if (status === 'succeeded') return 'green';
  if (status === 'failed') return 'red';
  if (status === 'unfinished') return 'blue';
  return 'amber';
}

/** When something started, for a person, in UTC; or a dash. */
export function startedText(at: number | null): string {
  if (at === null) return '—';
  return `${new Date(at).toISOString().slice(0, 10)} ${clock(at)} UTC`;
}

/** What calls used, for a person: calls, tokens and dollars. */
export function usageText(usage: Usage): string {
  if (usage.calls === 0 && usage.micro_usd === 0) return 'no calls';
  const calls = `${usage.calls} call${usage.calls === 1 ? '' : 's'}`;
  return `${calls} · ${count(usage.input_tokens)} in / ${count(usage.output_tokens)} out · ${usd(usage.micro_usd)}`;
}

export interface StepRow {
  position: number;
  name: string;
  /** Which execution recorded it: "execution 2", or "not recorded". */
  ran: string;
  /** Whether a later execution found it checkpointed. */
  reused: boolean;
  duration: string;
  usage: string;
  error: string | null;
}

/**
 * The steps of `run`, each with the execution that recorded it, whether a
 * later execution reused it from its checkpoint, how long it took and what
 * its own calls used: a step reused adds nothing, since it made no call.
 */
export function stepRows(run: RunShown): StepRow[] {
  const latest = run.attempts.reduce((n, a) => Math.max(n, a.attempt), 0);
  return run.steps.map((step) => ({
    position: step.position,
    name: step.name,
    ran: step.attempt === null ? 'not recorded' : `execution ${step.attempt}`,
    reused: step.attempt !== null && step.attempt < latest,
    duration: step.started_at !== null && step.completed_at !== null ? elapsed(step.completed_at - step.started_at) : '—',
    usage: usageText(step.usage),
    error: step.error,
  }));
}

/** The sum of the steps' usage: what the run's own usage says, when they agree. */
export function stepsTotal(run: RunShown): Usage {
  return run.steps.reduce(
    (sum, step) => ({
      calls: sum.calls + step.usage.calls,
      input_tokens: sum.input_tokens + step.usage.input_tokens,
      output_tokens: sum.output_tokens + step.usage.output_tokens,
      micro_usd: sum.micro_usd + step.usage.micro_usd,
    }),
    { calls: 0, input_tokens: 0, output_tokens: 0, micro_usd: 0 },
  );
}

/** Each execution, for a person. */
export function executionRows(run: RunShown): { attempt: number; started: string; said: string }[] {
  return run.attempts.map((a) => ({
    attempt: a.attempt,
    started: startedText(a.started_at),
    said: a.replayed > 0 ? `ran ${a.ran}, reused ${a.replayed} from checkpoints` : `ran ${a.ran}`,
  }));
}

/**
 * The API path of run `id`, or null for an id no run has: an empty one, or
 * `.` or `..`, which the browser would fold away to another path before it
 * asked.
 */
export function runPath(id: string): string | null {
  if (id === '' || id === '.' || id === '..') return null;
  return `/api/v0/runs/${encodeURIComponent(id)}`;
}
