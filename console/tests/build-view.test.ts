// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { permissionFacts, stepView } from '../src/lib/definitions-view.ts';
import type { Definitions } from '../src/lib/definitions-view.ts';
import { casesInOrder, latestByAtom, percent, provenanceText, rateText } from '../src/lib/evals-view.ts';
import type { KeptReports } from '../src/lib/evals-view.ts';
import { configPath, matching, sourceKind, valueText } from '../src/lib/config-view.ts';
import type { Configuration } from '../src/lib/config-view.ts';

// In the shapes `atomic definitions`, `atomic evals list` and `atomic config`
// print with --json; crates/atomic's tests check each against a real document.
const read = (name: string) => JSON.parse(readFileSync(new URL(`./fixtures/${name}`, import.meta.url), 'utf8'));
const definitions = read('definitions.json') as Definitions;
const evals = read('evals.json') as KeptReports;
const config = read('config.json') as Configuration;

test("an atom's permissions are each said, its variables by name only", () => {
  const [lite, exec] = definitions.atoms;
  assert.deepEqual(permissionFacts(lite), [
    ['Sandbox', 'the default for its kind'],
    ['Approvals', 'the default for its kind'],
    ['Network', 'no hosts'],
    ['External effects', 'none declared'],
    ['Environment', 'none set'],
  ]);
  assert.deepEqual(permissionFacts(exec), [
    ['Sandbox', 'the default for its kind'],
    ['Approvals', 'the default for its kind'],
    ['Network', 'api.example.test'],
    ['External effects', 'idempotent'],
    ['Command', 'python3 tools/send.py'],
    ['Environment', 'NOTE_TOKEN (names only)'],
  ]);
});

test("a workflow's steps show their kind and what they run, in order", () => {
  assert.deepEqual(definitions.workflows[0].steps.map(stepView), [
    { kind: 'Atom', detail: 'classify-note' },
    { kind: 'Gate', detail: "'Send it?' · after classify" },
    { kind: 'Atom', detail: 'send-note · reviewed by check-note · after approve' },
  ]);
  assert.deepEqual(stepView({ id: 'x', definition: { foreach: 'input.items' } }), { kind: 'Step', detail: 'foreach' });
});

test("each atom's newest report leads, the failing first, with how many are kept", () => {
  const atoms = latestByAtom(evals);
  assert.deepEqual(atoms.map((a) => [a.latest.id, a.kept]), [['2000-7-0-0', 2], ['1500-6-0-1', 1]]);
  const note = atoms[0].latest;
  assert.equal(rateText(note), '1 of 2 cases passed · 50% · 80% required');
  assert.equal(provenanceText(note), 'replayed from recordings · revision r2');
  assert.equal(provenanceText(atoms[1].latest), 'live');
  assert.deepEqual(casesInOrder(note.report).map((c) => c.passed), [false, true]);
  // A share just under a threshold never shows as reaching it.
  assert.equal(percent(0.799), 79);
  assert.equal(percent(0.8), 80);
  assert.deepEqual(latestByAtom({ reports: [], unreadable: [] }), []);
});

test('settings show as text with their layer, searchable, and another profile is only another read', () => {
  assert.deepEqual(config.settings.map((s) => valueText(s.value)), [
    'http://***@127.0.0.1:9/v1', 'fixture-model', 'CONSOLE_API_TEST_KEY', 'local', '3', '30', 'not set',
  ]);
  assert.deepEqual(config.settings.map((s) => sourceKind(s.source)), ['env', 'env', 'env', 'default', 'profile', 'file', 'flag']);
  assert.equal(sourceKind('/p/atomic.local.yaml:1'), 'file');
  assert.equal(sourceKind('detected: a local Ollama answered'), 'detected');
  assert.deepEqual(matching(config.settings, 'ATOMIC.CI').map((s) => s.setting), ['exec.connections_per_command']);
  assert.deepEqual(matching(config.settings, '  '), config.settings);
  assert.equal(configPath(null), '/api/v0/config');
  assert.equal(configPath('ci'), '/api/v0/config?profile=ci');
  assert.equal(configPath('a&b'), '/api/v0/config?profile=a%26b');
});
