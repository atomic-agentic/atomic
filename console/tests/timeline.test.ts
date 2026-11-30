// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { timeline } from '../src/lib/timeline.ts';
import type { RunShown } from '../src/lib/runs-view.ts';

const run = JSON.parse(readFileSync(new URL('./fixtures/run.json', import.meta.url), 'utf8')) as RunShown;

test("the timeline matches the run's step start and finish times", () => {
  const line = timeline(run, 1795046480000);
  const steps = line.bars.filter((b) => b.kind !== 'workflow');
  // Every started step, and none the store has not started.
  assert.deepEqual(steps.map((b) => b.label), ['pin', 'rank.turn', 'rank.publish', 'summarize.turn']);
  for (const bar of steps) {
    const step = run.steps.find((s) => s.name === bar.label)!;
    assert.equal(bar.start, step.started_at, bar.label);
    assert.equal(bar.end, step.completed_at, bar.label);
  }
  assert.equal(line.start, 1795046400000);
  assert.equal(line.end, 1795046470000);
  // rank.turn ran 1 s in, for 5 s, on a 70 s axis.
  const rank = steps[1];
  assert.equal(rank.kind, 'turn');
  assert.equal(rank.duration, '0:05');
  assert.equal(rank.place, 'at-1 wide-7');
});

test('each execution is a recovery point, and what it reused keeps its first place', () => {
  const line = timeline(run, 1795046480000);
  assert.deepEqual(line.recoveries.map((r) => [r.execution, r.recovered, r.said]), [
    [1, false, 'Execution 1 began: ran 3'],
    [2, true, 'Execution 2 recovered the run: reused 3 checkpointed steps, ran 2'],
  ]);
  const byName = Object.fromEntries(line.bars.map((b) => [b.label, b]));
  assert.equal(byName['rank.turn'].execution, 1);
  assert.equal(byName['rank.turn'].reused, true);
  assert.equal(byName['summarize.turn'].execution, 2);
  assert.equal(byName['summarize.turn'].reused, false);
  assert.equal(byName['summarize.turn'].failed, true);
  // Each step is drawn once: none completed in execution 1 appears again.
  assert.equal(line.bars.filter((b) => b.label === 'rank.turn').length, 1);
});

test('an unfinished run is drawn up to now', () => {
  const unfinished = { ...run, status: 'unfinished', steps: run.steps.map((s) => (s.name === 'summarize.turn' ? { ...s, completed_at: null } : s)) };
  const line = timeline(unfinished, 1795046500000);
  assert.equal(line.end, 1795046500000);
  const open = line.bars.find((b) => b.label === 'summarize.turn')!;
  assert.equal(open.end, null);
  assert.equal(open.duration, '0:39 so far');
  assert.equal(line.bars[0].end, null);
});
