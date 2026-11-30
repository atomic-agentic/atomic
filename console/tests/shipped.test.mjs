// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { SHIPPED, differences, packageOf, recorder, shippedPackages } from '../tools/shipped.mjs';

test("a module's package is the one under its last node_modules/", () => {
  assert.equal(packageOf('/w/console/node_modules/react-dom/cjs/react-dom.production.js'), 'react-dom');
  assert.equal(packageOf('/w/node_modules/@fontsource-variable/funnel-sans/files/x.woff2'), '@fontsource-variable/funnel-sans');
  assert.equal(packageOf('/w/node_modules/a/node_modules/@scope/b/index.js'), '@scope/b');
  assert.equal(packageOf('/w/console/src/lib/session.ts'), null);
  assert.equal(packageOf('/w/node_modules/@scope'), null);
});

test('only what lands in the built console counts, and rolldown and Astro by what they add', () => {
  const emitted = new Map();
  const plugin = recorder(emitted);
  plugin.generateBundle({}, {
    a: { type: 'chunk', fileName: '_astro/client.js', moduleIds: ['/n/node_modules/react/index.js', '\0rolldown/runtime.js'] },
    b: { type: 'asset', fileName: '_astro/font.woff2', originalFileNames: ['/n/node_modules/@fontsource-variable/funnel-sans/files/f.woff2'] },
    c: { type: 'chunk', fileName: 'chunks/server.mjs', moduleIds: ['/n/node_modules/@astrojs/runtime/dist/x.js'] },
  });
  const built = new Set(['_astro/client.js', '_astro/font.woff2', 'index.html']);
  assert.deepEqual(shippedPackages(emitted, built, false), ['@fontsource-variable/funnel-sans', 'react', 'rolldown']);
  assert.deepEqual(shippedPackages(emitted, built, true), ['@fontsource-variable/funnel-sans', 'astro', 'react', 'rolldown']);
});

test('a package the bundle holds but the list leaves out is named, and so is one listed but not shipped', () => {
  assert.deepEqual(differences(['left-pad', 'react'], ['react', 'react-dom']), { unlisted: ['left-pad'], unshipped: ['react-dom'] });
  assert.deepEqual(differences([...SHIPPED].sort(), SHIPPED), { unlisted: [], unshipped: [] });
});
