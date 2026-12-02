// SPDX-License-Identifier: Apache-2.0
import { createElement } from 'react';
import { Agent } from '../../packages/atomic-tsx/src/agent.tsx';
import { renderClaimed } from '../../packages/atomic-tsx/src/render-claimed.ts';

export { Output, Section, Session, Stable, Tool, Turn, Untrusted } from '../../packages/atomic-tsx/src/prompt.tsx';
export { step, useAgentState } from '../../packages/atomic-tsx/src/reconciler.ts';

const prefix = (lead) => ({ children }) => [lead, children, '\n'];
const wrap = (open, close = open) => ({ children }) => [open, children, close];

// Standalone MDX files compile standard Markdown syntax to HTML intrinsic tags.
// Map them to plain-text / Markdown prompt fragments so the Atomic reconciler
// never sees unsupported DOM elements.
const components = {
  p: ({ children }) => [children, '\n\n'],
  hr: () => '\n\n---\n\n',
  br: () => '\n',
  h1: prefix('# '),
  h2: prefix('## '),
  h3: prefix('### '),
  h4: prefix('#### '),
  h5: prefix('##### '),
  h6: prefix('###### '),
  strong: wrap('**'),
  em: wrap('*'),
  del: wrap('~~'),
  code: wrap('`'),
  pre: ({ children }) => ['```\n', children, '\n```\n\n'],
  ul: ({ children }) => [children, '\n'],
  ol: ({ children }) => [children, '\n'],
  li: prefix('- '),
  blockquote: prefix('> '),
  a: ({ href, children }) => (href ? ['[', children, `](${href})`] : children),
};

// The parent owns the claim and supplies its journal and epoch. The native
// channel has a single reader, so serialize round trips even for parallel tools.
export async function renderMdx(Content, journal, epoch, channel) {
  let sequence = 0;
  let pending = Promise.resolve();
  const call = (method, params) => {
    const next = pending.then(async () => {
      const id = ++sequence;
      channel.send({ id, method, params });
      const reply = await channel.receive();
      if (!reply || reply.id !== id) throw new Error('Invalid renderer host reply');
      if (reply.error) {
        const msg = typeof reply.error === 'string'
          ? reply.error
          : (reply.error.message ?? JSON.stringify(reply.error));
        throw new Error(msg);
      }
      return reply.result;
    });
    pending = next.catch(() => {});
    return next;
  };
  const host = {
    transport: 'ipc',
    fold: (req) => call('fold', req),
    append: (req) => call('append', req),
    turn: (req) => call('turn', req),
  };
  return renderClaimed(createElement(Agent, null, createElement(Content, { components })), host, journal, epoch);
}
