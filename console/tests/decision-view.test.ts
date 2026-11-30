// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import type { Gate } from '../src/lib/atomic.ts';
import { choices, deadlineText, decisionView, resolutionText, shown, valueText } from '../src/lib/decision-view.ts';
import type { Park } from '../src/lib/decision-view.ts';

// The same file crates/atomic's tests read as `atomic gates list --json
// --all` and `atomic parks list --json` records.
const fixture = JSON.parse(readFileSync(new URL('./fixtures/decisions.json', import.meta.url), 'utf8')) as { gates: Gate[]; parks: Park[] };

test('every open gate, question and park waits, and every resolved gate is history', () => {
  const view = decisionView(fixture.gates, fixture.parks);
  assert.deepEqual(view.waiting.map((item) => [item.kind, item.id]), [
    ['approval', 'run-1:ship'],
    ['question', 'run-2:tone'],
    ['park', 'run-6:3'],
  ]);
  assert.deepEqual(view.history.map((gate) => gate.id), ['run-3:accept', 'run-4:wait', 'run-5:pick']);
  // Each record the API gave is in the view, none dropped.
  assert.equal(view.waiting.length + view.history.length, fixture.gates.length + fixture.parks.length);
});

test('a waiting gate keeps its proposal, evidence digests, approvers and deadline', () => {
  const [approval, question] = decisionView(fixture.gates, fixture.parks).waiting;
  assert.ok(approval.kind === 'approval');
  assert.equal(approval.gate.proposal, fixture.gates[0].proposal);
  assert.deepEqual(approval.gate.evidence, fixture.gates[0].evidence);
  assert.deepEqual(approval.gate.approvers, ['local:operator']);
  assert.equal(deadlineText(approval.gate, 1795046400000), '1h 0m left, then it rejects');
  assert.equal(deadlineText(approval.gate, 1795050000001), 'Deadline passed at 01:00:00 UTC; it rejects');
  assert.ok(question.kind === 'question');
  assert.deepEqual(choices(question.gate), ['warm', 'plain']);
  assert.equal(deadlineText(question.gate, 0), 'No deadline');
  assert.deepEqual(question.gate.approvers, ['local:operator', 'group:support']);
});

test('every resolution is said, and none is mistaken for another', () => {
  const said = decisionView(fixture.gates, fixture.parks).history.map((gate) => resolutionText(gate.resolution));
  assert.deepEqual(said, [
    'Approved by local:operator at 22:30:00 UTC: looks right',
    'Expired at 20:26:40 UTC, so it rejected',
    'Silence selected email at 17:40:00 UTC',
  ]);
  assert.equal(resolutionText(null), 'Waiting');
  assert.equal(
    resolutionText({ decided: { verdict: 'reject', by: 'local:operator', comment: null, command: 'c', at: 0 } }),
    'Rejected by local:operator at 00:00:00 UTC',
  );
  assert.equal(
    resolutionText({ decided: { verdict: 'approve', by: 'local:operator', comment: null, answer: 'warm', command: 'c', at: 0 } }),
    'Answered warm by local:operator at 00:00:00 UTC',
  );
});

test('a value is shown as text, markup and all', () => {
  assert.equal(valueText('<script>x</script>'), '<script>x</script>');
  assert.equal(valueText({ notes: '<b>bold</b>' }), '{\n  "notes": "<b>bold</b>"\n}');
  assert.equal(valueText(null), 'null');
});

test('the panel stays on what the person read, and says when it is gone', () => {
  const view = decisionView(fixture.gates, fixture.parks);
  // The first time, the first that waits, which the screen then pins.
  const first = shown(view, null, null);
  assert.ok(first.state === 'item' && first.item.id === 'run-1:ship');
  // Decided or expired elsewhere: the next poll no longer lists it.
  const later = decisionView(fixture.gates.filter((g) => g.id !== 'run-1:ship'), fixture.parks);
  assert.deepEqual(shown(later, null, 'run-1:ship'), { state: 'gone', id: 'run-1:ship' });
  // Named in the address, the same: never another item in its place.
  assert.deepEqual(shown(later, 'run-1:ship', null), { state: 'gone', id: 'run-1:ship' });
  const named = shown(view, 'run-2:tone', 'run-1:ship');
  assert.ok(named.state === 'item' && named.item.id === 'run-2:tone');
  assert.deepEqual(shown(decisionView([], []), null, null), { state: 'nothing' });
});
