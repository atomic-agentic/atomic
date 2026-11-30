// SPDX-License-Identifier: Apache-2.0
//
// A run's step timeline, from the durable step timing `atomic runs show
// --json` prints: the workflow's span, each step's and each turn's from its
// start to its finish, and where each execution began. A later execution
// that recovered the run reused the steps an earlier one had checkpointed,
// so those keep the place and time of the execution that ran them; nothing
// completed is drawn twice.

import { elapsed } from './format.ts';
import { placed } from './geometry.ts';
import type { RunShown } from './runs-view.ts';

export interface Bar {
  label: string;
  /** The run as a whole, one of its steps, or an atom's turn. */
  kind: 'workflow' | 'step' | 'turn';
  /** The execution that ran it; null for the run as a whole. */
  execution: number | null;
  /** Whether a later execution found it checkpointed and reused it. */
  reused: boolean;
  /** Errored. */
  failed: boolean;
  start: number;
  /** When it finished; null while it runs. */
  end: number | null;
  duration: string;
  /** Its place on the time axis, as geometry classes. */
  place: string;
}

export interface Recovery {
  execution: number;
  at: number;
  /** Whether it began from an earlier execution's checkpoints. */
  recovered: boolean;
  said: string;
  place: string;
}

export interface Timeline {
  start: number;
  end: number;
  bars: Bar[];
  recoveries: Recovery[];
}

/**
 * The timeline of `run`, drawn up to `now` for what has not finished: its
 * axis from the first execution's start to the last finish it knows. A step
 * the store has not started is left out: it has no time to show.
 */
export function timeline(run: RunShown, now: number): Timeline {
  const starts = [...run.attempts.map((a) => a.started_at), ...run.steps.flatMap((s) => (s.started_at === null ? [] : [s.started_at]))];
  const start = starts.length === 0 ? now : Math.min(...starts);
  const finishes = run.steps.flatMap((s) => (s.completed_at === null ? [] : [s.completed_at]));
  const running = run.status === 'unfinished' || run.steps.some((s) => s.started_at !== null && s.completed_at === null);
  const end = Math.max(start + 1, ...finishes, running ? now : start + 1);
  const span = end - start;
  const at = (t: number) => ((t - start) / span) * 100;
  const latest = run.attempts.reduce((n, a) => Math.max(n, a.attempt), 0);
  const bar = (b: Omit<Bar, 'duration' | 'place'>): Bar => {
    const until = b.end ?? end;
    return {
      ...b,
      duration: b.end === null ? `${elapsed(until - b.start)} so far` : elapsed(b.end - b.start),
      place: placed(at(b.start), Math.max(1, at(until) - at(b.start))),
    };
  };
  const workflowEnd = running ? null : finishes.length === 0 ? null : Math.max(...finishes);
  const bars: Bar[] = [
    bar({ label: run.workflow, kind: 'workflow', execution: null, reused: false, failed: run.status === 'failed', start, end: workflowEnd }),
    ...run.steps
      .filter((s) => s.started_at !== null)
      .map((s) =>
        bar({
          label: s.name,
          kind: s.name.endsWith('.turn') ? 'turn' : 'step',
          execution: s.attempt,
          reused: s.attempt !== null && s.attempt < latest,
          failed: s.error !== null,
          start: s.started_at as number,
          end: s.completed_at,
        }),
      ),
  ];
  const recoveries = run.attempts.map((a) => ({
    execution: a.attempt,
    at: a.started_at,
    recovered: a.replayed > 0,
    said: a.replayed > 0
      ? `Execution ${a.attempt} recovered the run: reused ${a.replayed} checkpointed step${a.replayed === 1 ? '' : 's'}, ran ${a.ran}`
      : `Execution ${a.attempt} began: ran ${a.ran}`,
    place: placed(at(a.started_at), 1),
  }));
  return { start, end, bars, recoveries };
}
