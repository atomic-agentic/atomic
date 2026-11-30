// SPDX-License-Identifier: Apache-2.0
//
// What a run, a model, an author or a command wrote is shown as text on every
// console screen: every record's text is given markup, each screen's view is
// rendered, and none of that markup comes out as markup. The views are
// bundled with rolldown, the console's own build tool, for Node to import.
import assert from 'node:assert/strict';
import { mkdtemp, readFile, readdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'rolldown';

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, '..');

/** Markup a record might carry: a script, an element with a handler, a link out. */
const MARKUP = '<script>alert(1)</script><img src=x onerror=alert(2)><a href="javascript:alert(3)">x</a>';

/** Fields whose value picks how a record is drawn rather than being shown. */
const CHOOSES = new Set(['kind', 'status', 'type', 'trust', 'source', 'tier', 'layout', 'outcome', 'period', 'state', 'effect']);

/** `value` with `MARKUP` after every string it holds but those that choose. */
function tainted(value, key = '') {
  if (typeof value === 'string') return CHOOSES.has(key) ? value : value + MARKUP;
  if (Array.isArray(value)) return value.map((v) => tainted(v, key));
  if (value && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, tainted(v, k)]));
  return value;
}

async function fixture(name) {
  return JSON.parse(await readFile(path.join(here, 'fixtures', name), 'utf8'));
}

async function records() {
  const run = await fixture('run.json');
  return {
    decisions: await fixture('decisions.json'),
    run,
    runs: [{ run: run.run, workflow: run.workflow, status: run.status, error: run.error, layout: run.layout, executor: run.executor, started_at: run.attempts[0]?.started_at ?? null }],
    graph: await fixture('graph.json'),
    goals: await fixture('goals.json'),
    definitions: await fixture('definitions.json'),
    evals: await fixture('evals.json'),
    config: await fixture('config.json'),
    error: 'the console answered 500',
  };
}

async function bundled() {
  const dir = await mkdtemp(path.join(tmpdir(), 'atomic-console-escaping-'));
  const file = path.join(dir, 'pages.mjs');
  await build({
    input: path.join(here, 'escaping', 'pages.tsx'),
    cwd: root,
    platform: 'node',
    logLevel: 'silent',
    output: { file, format: 'esm' },
  });
  try {
    return await import(pathToFileURL(file).href);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

/** Each element an HTML string opens, by name. */
function elements(html) {
  return [...html.matchAll(/<([a-zA-Z][a-zA-Z0-9-]*)/g)].map((m) => m[1].toLowerCase());
}

test('every screen shows the markup in its records as text', async () => {
  const { pages } = await bundled();
  const plain = pages(await records());
  const shown = pages(tainted(await records()));
  assert.ok(shown.length >= 20, `only ${shown.length} views rendered`);
  let carried = 0;
  for (const [index, [name, html]] of shown.entries()) {
    // Markup in a record adds no element: the screen draws the same elements.
    assert.deepEqual(elements(html), elements(plain[index][1]), `${name} drew an element its records carried`);
    for (const raw of ['<script', '<img']) {
      assert.ok(!html.includes(raw), `${name} holds ${raw}: ${html}`);
    }
    // In a tag, the only place markup acts: no handler, and every link and
    // source a path on the console itself.
    for (const [tag] of html.matchAll(/<[a-zA-Z][^>]*>/g)) {
      for (const [, attribute, quoted] of tag.matchAll(/\s([^\s=>]+)(?:="([^"]*)")?/g)) {
        assert.doesNotMatch(attribute, /^on/i, `${name} drew ${tag}`);
        if (/^(href|src|action|formaction)$/i.test(attribute)) {
          assert.match(quoted ?? '', /^\/(?!\/)/, `${name} drew ${tag}`);
        }
      }
    }
    if (html.includes('&lt;script&gt;alert(1)&lt;/script&gt;')) carried += 1;
  }
  // The markup reached the page, as text, on every screen that shows records.
  assert.equal(carried, shown.length, shown.filter(([, html]) => !html.includes('&lt;script&gt;')).map(([name]) => name).join(', '));
});

test('no console source writes HTML from a string', async () => {
  const sources = [];
  const walk = async (dir) => {
    for (const entry of await readdir(dir, { withFileTypes: true })) {
      const at = path.join(dir, entry.name);
      if (entry.isDirectory()) await walk(at);
      else if (/\.(tsx?|mjs|js|astro)$/.test(entry.name)) sources.push(at);
    }
  };
  await walk(path.join(root, 'src'));
  assert.ok(sources.length > 20, `only ${sources.length} sources`);
  const writers = /dangerouslySetInnerHTML|\.innerHTML|\.outerHTML|insertAdjacentHTML|document\.write|createContextualFragment|set:html|DOMParser/;
  for (const source of sources) {
    const text = await readFile(source, 'utf8');
    const found = text.match(writers);
    assert.equal(found, null, `${path.relative(root, source)} writes HTML: ${found?.[0]}`);
  }
});
