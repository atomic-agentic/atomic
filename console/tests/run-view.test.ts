import assert from 'node:assert/strict';
import { test } from 'node:test';
import { now, pipeline, run } from '../src/data/run-record.ts';
import { decided } from '../src/data/decisions.ts';
import { clock } from '../src/lib/format.ts';
import { stepRows } from '../src/lib/run-view.ts';

test('gate rows use gate records and durable checkpoints', () => {
  const rows = stepRows(run, pipeline, now);
  const approved = rows.find((row) => row.name === 'approve-plan');
  const waiting = rows.find((row) => row.name === 'accept');
  assert.equal(approved?.outcome, 'Approved by operator');
  assert.equal(approved?.from, 'from checkpoint');
  assert.equal(approved?.time, '2:41');
  assert.equal(waiting?.state, 'open');
  assert.equal(waiting?.time, '12:06');
});

test('review publications use verdicts and findings before the candidate is published', () => {
  const partialRun = {
    ...run,
    steps: run.steps.filter((step) => step.name !== 'implement.publish'),
  };
  const rows = stepRows(partialRun, pipeline, now);
  assert.equal(rows.find((row) => row.name === 'implement')?.outcome, 'In progress');
  assert.deepEqual(rows.filter((row) => row.name.startsWith('review.')).map((row) => [row.name, row.what, row.outcome]), [
    ['review.0', 'review-patch', 'Changes requested, 2 findings'],
    ['review.0', 'review-patch', 'Approved'],
    ['review.1', 'security-review', 'Approved'],
  ]);
});

test('a defaulted gate is distinct from an expired gate', () => {
  const defaultedRun = {
    ...run,
    gates: run.gates.map((gate) => gate.step === 'accept'
      ? { ...gate, resolution: { defaulted: { at: now, answer: 'neutral' } } }
      : gate),
  };
  const row = stepRows(defaultedRun, pipeline, now).find((step) => step.name === 'accept');
  assert.equal(row?.state, 'done');
  assert.equal(row?.outcome, 'Default answer selected');
});

test('decision history uses the same approval record as the run', () => {
  const gate = run.gates.find((entry) => entry.step === 'approve-plan');
  assert.ok(gate?.resolution && 'decided' in gate.resolution);
  assert.deepEqual(decided.find((entry) => entry.title === gate.title), {
    title: gate.title,
    how: `approved · operator · terminal · ${clock(gate.resolution.decided.at).slice(0, 5)}`,
  });
});
