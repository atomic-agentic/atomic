// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import test from 'node:test';
import { keyFromFragment, ownApiPath } from '../src/lib/session.ts';

test('only a fragment of 64 hex digits is a page key', () => {
  const key = 'a'.repeat(64);
  assert.equal(keyFromFragment(`#k=${key}`), key);
  for (const hash of ['', '#', `#k=${key}x`, `#k=${'A'.repeat(64)}`, `#k=${'a'.repeat(63)}`, `#x=${key}`, `?k=${key}`, `#k=${key}&more`]) {
    assert.equal(keyFromFragment(hash), null, hash);
  }
});

test('the key goes only to the console\'s own API on its own origin', () => {
  for (const path of ['/api/v0/gates', '/api/v0/gates?all=true', '/api/v0/graph/items/bd-1', '/api/v0/parks/run%3A1/release']) {
    assert.ok(ownApiPath(path), path);
  }
  for (const path of ['//evil.example/api/v0/gates', 'http://127.0.0.1:9/api/v0/gates', '/api/v1/gates', '/runs/', 'api/v0/gates', '/api/v0/../x\n', '/api/v0/a b']) {
    assert.ok(!ownApiPath(path), path);
  }
});
