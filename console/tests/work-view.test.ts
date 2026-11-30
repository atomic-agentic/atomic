// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { checksText, goalCounts, goalName, holderText, itemCounts, kindOf, limitsText, measureText } from '../src/lib/work-view.ts';
import type { GoalBrief, GoalListed, GraphItem, ItemCriteria, ItemPolicy, ReadyItem, SearchHit } from '../src/lib/work-view.ts';

// In the shapes `atomic graph` and `atomic goals --json` print; crates/atomic's
// tests check each against a real document.
const graph = JSON.parse(readFileSync(new URL('./fixtures/graph.json', import.meta.url), 'utf8')) as { ready: ReadyItem[]; item: GraphItem; search: { results: SearchHit[] }; criteria: ItemCriteria; policy: ItemPolicy };
const goals = JSON.parse(readFileSync(new URL('./fixtures/goals.json', import.meta.url), 'utf8')) as { goals: GoalListed[]; brief: GoalBrief };

test('a ready item of either shape shows its kind, and an item its blockers, edges and handoffs', () => {
  assert.deepEqual(graph.ready.map(kindOf), ['task', 'task']);
  assert.deepEqual(itemCounts(graph.item), { blockers: 1, edges: 2, handoffs: 1 });
  assert.equal(holderText(graph.item), 'Claimed by run-1 (lease 3)');
  assert.equal(holderText({ ...graph.item, holder: null }), 'Not claimed');
});

test('a goal shows its limits, measure, wakes, work items and feedback as the CLI counts them', () => {
  assert.equal(goalName('goal-review'), 'review');
  assert.deepEqual(goalCounts(goals.brief), { wakes: 2, acted: 1, open: 1, closed: 1, feedback: 1 });
  assert.equal(limitsText(goals.brief), '55 of 100 tokens and 1 of 3 wakes left this day');
  assert.equal(measureText(goals.brief), 'CEL 1 + 1; last 2 at 00:00:00 UTC');
  assert.equal(measureText({ ...goals.brief, measure: null }), 'CEL 1 + 1; not sampled yet');
  assert.deepEqual(goals.goals.map((g) => g.active), [true, false]);
});

test("an item's checks are its close policy and its criteria", () => {
  assert.deepEqual(checksText(graph.criteria, graph.policy), [
    'Closes with commit (item, set by local:operator)',
    '1 structured criteria, set by local:operator',
  ]);
  assert.deepEqual(checksText({ ...graph.criteria, criteria: [], set_by: null }, { ...graph.policy, policy: null }), [
    'No close policy of its own',
    'No structured criteria',
  ]);
});
