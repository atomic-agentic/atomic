// SPDX-License-Identifier: Apache-2.0
import { createElement } from 'react';
import { Agent } from '../../packages/atomic-tsx/src/agent.tsx';
import { renderClaimed } from '../../packages/atomic-tsx/src/render-claimed.ts';

export { Agent };
export { Output, Section, Session, Stable, Tool, Turn, Untrusted } from '../../packages/atomic-tsx/src/prompt.tsx';
export { Result, Scope, Sequence, step, useAgentState } from '../../packages/atomic-tsx/src/reconciler.ts';

const components = {
  p: ({ children }) => children,
  hr: () => '\n\n',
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
      if (reply.error) throw new Error(reply.error.message);
      return reply.result;
    });
    pending = next;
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
