// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { executionRows, runPath, startedText, statusTone, stepRows, stepsTotal, usageText } from '../src/lib/runs-view.ts';
import type { RunShown } from '../src/lib/runs-view.ts';

// In the shape `atomic runs show --json` prints; crates/atomic's tests check
// it has every field a real document has, and no other.
const run = JSON.parse(readFileSync(new URL('./fixtures/run.json', import.meta.url), 'utf8')) as RunShown;

test('both executions are shown, and what the later one reused', () => {
  assert.deepEqual(executionRows(run), [
    { attempt: 1, started: '2026-11-19 00:00:00 UTC', said: 'ran 3' },
    { attempt: 2, started: '2026-11-19 00:01:00 UTC', said: 'ran 2, reused 3 from checkpoints' },
  ]);
  const rows = stepRows(run);
  assert.deepEqual(rows.map((r) => [r.name, r.ran, r.reused]), [
    ['pin', 'execution 1', true],
    ['rank.turn', 'execution 1', true],
    ['rank.publish', 'execution 1', true],
    ['summarize.turn', 'execution 2', false],
    ['summarize.publish', 'not recorded', false],
  ]);
});

test('each step shows its own usage, and a reused step adds none to the run', () => {
  const rows = stepRows(run);
  assert.equal(rows[1].usage, '1 call · 120 in / 30 out · $0.00');
  assert.equal(rows[0].usage, 'no calls');
  assert.deepEqual(stepsTotal(run), run.usage);
  assert.equal(usageText(run.usage), '2 calls · 200 in / 50 out · $0.00');
  assert.equal(rows[1].duration, '0:05');
  assert.equal(rows[4].duration, '—');
  assert.equal(rows[3].error, 'a <script> error');
});

test('statuses and times read plainly', () => {
  assert.equal(statusTone('succeeded'), 'green');
  assert.equal(statusTone('failed'), 'red');
  assert.equal(statusTone('unfinished'), 'blue');
  assert.equal(statusTone('parked'), 'amber');
  assert.equal(startedText(null), '—');
});

test("a run's id is asked for as itself, and one no run has is not asked for", () => {
  assert.equal(runPath('shown-1'), '/api/v0/runs/shown-1');
  assert.equal(runPath('a:b/c'), '/api/v0/runs/a%3Ab%2Fc');
  for (const id of ['', '.', '..']) assert.equal(runPath(id), null, id);
});
