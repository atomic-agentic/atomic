// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { problems } from '../tools/strict.mjs';

test('what a strict policy would block is listed', () => {
  assert.deepEqual(problems('a.html', '<p style="left: 1%">x</p>'), ['a.html: a style attribute on <p>']);
  assert.deepEqual(problems('a.html', '<button onclick="go()">x</button>'), ['a.html: an event-handler attribute onclick on <button>']);
  assert.deepEqual(problems('a.html', '<script>go()</script>'), ['a.html: an inline script']);
  assert.deepEqual(problems('a.html', '<style>p{}</style>'), ['a.html: an inline style element']);
  assert.deepEqual(problems('a.html', '<a href="javascript:go()">x</a>'), [
    'a.html: <a href> leaves the console: javascript:go()',
    'a.html: a javascript: URL on <a>',
  ]);
});

test('a URL to another host is listed wherever it is, loopback and namespaces are not', () => {
  assert.deepEqual(problems('a.html', '<link rel="stylesheet" href="https://fonts.example/x.css">'), [
    'a.html: names another host: https://fonts.example/x.css',
    'a.html: <link href> leaves the console: https://fonts.example/x.css',
  ]);
  assert.deepEqual(problems('a.html', '<img src="//cdn.example/x.png">'), ['a.html: <img src> leaves the console: //cdn.example/x.png']);
  assert.deepEqual(problems('a.js', 'fetch(`https://telemetry.example/v1`)'), ['a.js: names another host: https://telemetry.example/v1']);
  assert.deepEqual(problems('a.css', '@font-face{src:url(https://fonts.example/f.woff2)}'), [
    'a.css: names another host: https://fonts.example/f.woff2',
    'a.css: a stylesheet loads https://fonts.example/f.woff2',
  ]);
});

test('an allowed URL passes only exactly, and only in its own file', () => {
  const client = 'modules/vendor/react-dom-client.js';
  assert.deepEqual(problems(client, 'e.namespaceURI===`http://www.w3.org/2000/svg`'), []);
  assert.deepEqual(problems(client, 'x=`http://www.w3.org/2000/svgs`'), [`${client}: names another host: http://www.w3.org/2000/svgs`]);
  assert.deepEqual(problems('_astro/other.Dnm24enK.js', 'x=`http://www.w3.org/2000/svg`'), ['_astro/other.Dnm24enK.js: names another host: http://www.w3.org/2000/svg']);
  assert.deepEqual(problems('favicon.svg', '<svg xmlns="http://www.w3.org/2000/svg"/>'), []);
  assert.deepEqual(problems('index.html', '<code>http://127.0.0.1:11434/v1</code>'), ['index.html: names another host: http://127.0.0.1:11434/v1']);
  // The configuration page shows the project's settings from the API, so its
  // built page holds no URL of its own.
  assert.deepEqual(problems('config/index.html', '<code>http://127.0.0.1:11434/v1</code>'), ['config/index.html: names another host: http://127.0.0.1:11434/v1']);
});

test('a stylesheet may not load a data: URL, which the policy blocks', () => {
  assert.deepEqual(problems('a.css', '@font-face{src:url(data:font/woff2;base64,AAAA)}'), ['a.css: a stylesheet loads a data: URL, which the policy blocks']);
  assert.deepEqual(problems('a.css', ".x{background:url( 'data:image/png;base64,AAAA' )}"), ['a.css: a stylesheet loads a data: URL, which the policy blocks']);
  assert.deepEqual(problems('a.css', '.x{background:url(/_astro/x.png)}'), []);
});
