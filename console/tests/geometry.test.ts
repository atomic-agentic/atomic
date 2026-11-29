// SPDX-License-Identifier: Apache-2.0
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { MAX_DEPTH, depth, placed, tall, used } from '../src/lib/geometry.ts';

test('geometry classes are whole, clamped percents and depths', () => {
  assert.equal(placed(7, 30), 'at-7 wide-30');
  assert.equal(placed(-3, 140), 'at-0 wide-100');
  assert.equal(tall(88.88888888888889), 'tall-89');
  assert.equal(tall(Number.NaN), 'tall-0');
  assert.equal(used(100), 'used-100');
  assert.equal(depth(2), 'depth-2');
  assert.equal(depth(MAX_DEPTH + 5), `depth-${MAX_DEPTH}`);
});

test('geometry.css has a rule for every class geometry.ts can name', () => {
  const css = readFileSync(new URL('../src/styles/geometry.css', import.meta.url), 'utf8');
  for (let n = 0; n <= 100; n++) {
    for (const rule of [`.at-${n} { left: ${n}%; }`, `.wide-${n} { width: ${n}%; }`, `.tall-${n} { height: ${n}%; }`, `.used-${n} { --used: ${n}%; }`]) {
      assert.ok(css.includes(rule), rule);
    }
  }
  for (let n = 0; n <= MAX_DEPTH; n++) assert.ok(css.includes(`.depth-${n} { --depth: ${n}; }`));
});
