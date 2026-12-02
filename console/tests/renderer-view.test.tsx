// SPDX-License-Identifier: Apache-2.0

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { renderToStaticMarkup } from 'react-dom/server';
import RendererRunView from '../src/components/react/RendererRun.tsx';
import type { RendererRun } from '../src/lib/renderer-view.ts';

const run: RendererRun = {
  run: 'fix-ci',
  workflow: 'Fix <script>CI</script>',
  status: 'unfinished',
  renderer: {
    work_item: 'fix-ci-bead',
    through: 9,
    snapshot_through: 3,
    claim_changes: 1,
    earlier_events: 0,
    earlier_requests: 0,
    events: [{
      sequence: 9, epoch: 2, kind: 'ask', scope: 'accept <img>', status: null,
      thread: null, turn: null, input_tokens: null, output_tokens: null,
      gate: { id: 'approval&item=unrelated', resolved: false },
    }],
    pending: [],
  },
};

test('a renderer run links its work item and offers journal replay', () => {
  const html = renderToStaticMarkup(<RendererRunView run={run} replay={false} />);
  assert.match(html, /What happened/);
  assert.match(html, /Claim changes<\/dt><dd>1/);
  assert.match(html, /href="\/graph\/\?item=fix-ci-bead"/);
  assert.match(html, /href="\/timeline\/\?run=fix-ci"/);
  assert.match(html, /Fix &lt;script&gt;CI&lt;\/script&gt;/);
  assert.match(html, /accept &lt;img&gt;/);
  assert.doesNotMatch(html, /<script|<img/);
});

test('renderer replay selects a committed event and only links its recorded gate', () => {
  const html = renderToStaticMarkup(<RendererRunView run={run} replay />);
  assert.match(html, /aria-valuetext="Sequence 9, Question opened"/);
  assert.match(html, /href="\/decisions\/\?item=approval%26item%3Dunrelated"/);
  assert.doesNotMatch(html, /Input tokens|Output tokens/);
});
