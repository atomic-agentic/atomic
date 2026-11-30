// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import test from 'node:test';
import { checksText, foundLink, goalCounts, goalName, holderText, itemCounts, kindOf, limitsText, measureText, SEARCH_STATES, searchPath } from '../src/lib/work-view.ts';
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

test('the search box asks the API for its phrase in the state it names, and nothing without a phrase', () => {
  assert.equal(searchPath('quartz lantern', null), '/api/v0/graph/search?q=quartz+lantern');
  assert.equal(searchPath('quartz lantern', ''), '/api/v0/graph/search?q=quartz+lantern');
  assert.equal(searchPath('quartz lantern', 'open'), '/api/v0/graph/search?q=quartz+lantern&status=open');
  assert.equal(searchPath('a&status=closed', 'open'), '/api/v0/graph/search?q=a%26status%3Dclosed&status=open');
  // A state the graph does not know goes to the API, which refuses it.
  assert.equal(searchPath('x', 'bogus'), '/api/v0/graph/search?q=x&status=bogus');
  assert.equal(searchPath(null, 'open'), null);
  assert.equal(searchPath('   ', 'open'), null);
  // Each state but "any" is one `atomic graph search --status` takes.
  assert.deepEqual(SEARCH_STATES.map((s) => s.value), ['', 'open', 'in_progress', 'blocked', 'deferred', 'closed', 'pinned']);
});

test('a found item opens by its canonical id, with the search kept', () => {
  const [, closed] = graph.search.results;
  assert.equal(foundLink(closed.id, 'quartz lantern', 'closed'), '/graph/?item=bd-done&q=quartz+lantern&status=closed');
  assert.equal(foundLink('bd-1.2/x', 'quartz', ''), '/graph/?item=bd-1.2%2Fx&q=quartz');
  assert.equal(foundLink('bd-done', null, 'open'), '/graph/?item=bd-done');
});

test("a hit's excerpt and title are its text, markup included, and no screen writes a string as HTML", () => {
  const [, closed] = graph.search.results;
  assert.equal(closed.excerpt, 'Traced the quartz lantern regression <img src=x onerror=alert(1)> broke the <b>preview</b> Escape & keep');
  assert.equal(closed.title, 'Finished <b>work</b>');
  // The screens show records as React text children: none of them hands a
  // string to the DOM as markup.
  const sinks = /dangerouslySetInnerHTML|innerHTML|outerHTML|insertAdjacentHTML|document\.write|set:html/;
  const sources = (readdirSync(new URL('../src/', import.meta.url), { recursive: true }) as string[])
    .filter((name) => /\.(tsx|ts|astro)$/.test(name));
  assert.ok(sources.includes('components/react/Work.tsx'), sources.join(' '));
  for (const name of sources) {
    assert.doesNotMatch(readFileSync(new URL(`../src/${name}`, import.meta.url), 'utf8'), sinks, name);
  }
});
