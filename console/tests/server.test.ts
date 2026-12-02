// SPDX-License-Identifier: Apache-2.0

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { render, renderPages } from '../src/server.tsx';
import { routes } from '../src/routes.ts';
import { problems } from '../tools/strict.mjs';

test('all routes render a static shell with same-origin assets', () => {
  const pages = renderPages();
  assert.deepEqual(Object.keys(pages), Object.keys(routes));
  for (const [route, html] of Object.entries(pages)) {
    assert.ok(html.startsWith('<!doctype html>'), route);
    assert.ok(html.includes('data-route="' + route + '"'), route);
    assert.ok(html.includes('href="#workspace"'), route);
    assert.ok(html.includes('<script type="module" src="/modules/client.tsx">'), route);
    assert.ok(html.includes("Reading the project's records") || html.includes('Reading the project&#x27;s records'), route);
    assert.deepEqual(problems('index.html', html), [], route);
  }
});

test('the renderer accepts routes from its manifest', () => {
  assert.throws(() => render('/fleet/'), /Unknown console route/);
  assert.throws(() => render('/runs/?run=sample'), /Unknown console route/);
});
