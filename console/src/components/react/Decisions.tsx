// SPDX-License-Identifier: Apache-2.0
//
// The Decisions screen on the project's own records: what waits for a
// person (open gates and questions, then parked runs) and what was resolved,
// read from the console's API every few seconds. Everything a run, a model
// or a command wrote is shown as text, never as markup.

import { useEffect, useState } from 'react';
import type { Gate } from '../../lib/atomic.ts';
import { choices, deadlineText, decisionView, resolutionText, valueText } from '../../lib/decision-view.ts';
import type { Park, Waiting } from '../../lib/decision-view.ts';
import { api } from '../../lib/session.ts';

/** How often the screen asks again, in milliseconds. */
const POLL = 5000;

type Loaded =
  | { state: 'loading' }
  | { state: 'no-session' }
  | { state: 'error'; message: string }
  | { state: 'ready'; gates: Gate[]; parks: Park[]; at: number };

/** The message of an API error document, or a status. */
function problem(status: number, body: unknown): string {
  const error = (body as { error?: { description?: unknown } } | null)?.error;
  return typeof error?.description === 'string' ? error.description : `the console answered ${status}`;
}

async function load(): Promise<Loaded> {
  const [gates, parks] = await Promise.all([api('/api/v0/gates?all=true'), api('/api/v0/parks')]);
  if (gates.status === 401 || parks.status === 401) return { state: 'no-session' };
  if (gates.status !== 200) return { state: 'error', message: problem(gates.status, gates.body) };
  if (parks.status !== 200) return { state: 'error', message: problem(parks.status, parks.body) };
  if (!Array.isArray(gates.body) || !Array.isArray(parks.body)) {
    return { state: 'error', message: 'the console answered something that is not a list' };
  }
  return { state: 'ready', gates: gates.body as Gate[], parks: parks.body as Park[], at: Date.now() };
}

/** The item the address names, `?item=<id>`. */
function named(): string | null {
  return new URLSearchParams(window.location.search).get('item');
}

function itemHref(id: string): string {
  return `/decisions/?item=${encodeURIComponent(id)}`;
}

function Evidence({ gate }: { gate: Gate }) {
  return (
    <details className="disclosure" open>
      <summary><span>Proposal and evidence</span><small>{gate.evidence.length} digests</small></summary>
      <div className="disclosure-body">
        <div className="record-stack"><strong>Proposal digest</strong><code data-proposal>{gate.proposal}</code></div>
        <p className="footnote">A changed proposal requires a new decision.</p>
        {gate.evidence.map((digest) => <div className="evidence-entry" key={digest}><span>Evidence</span><code className="digest" data-evidence>{digest}</code></div>)}
      </div>
    </details>
  );
}

function GateFacts({ gate, at }: { gate: Gate; at: number }) {
  return (
    <div className="decision-facts">
      <span data-deadline>{deadlineText(gate, at)}</span>
      <span className="approval-tier" data-approvers>{gate.tier} tier · {gate.approvers.join(', ')}</span>
    </div>
  );
}

function Detail({ item, at }: { item: Waiting; at: number }) {
  const tone = item.kind === 'question' ? 'blue' : 'amber';
  const label = item.kind === 'approval' ? 'Approval' : item.kind === 'question' ? 'Question' : 'Parked run';
  return (
    <section className="console-panel decision-detail" aria-labelledby="decision-title" data-decision={item.id}>
      <div className="record-heading">
        <a className="quiet-link mobile-back" href="/decisions/"><span aria-hidden="true">‹</span> Back to queue</a>
        <div className="decision-kicker">
          <span className="state-pill" data-tone={tone}>{label}</span>
          <span className="mono-secondary">{item.run} · {item.step}</span>
        </div>
        <h2 id="decision-title">{item.title}</h2>
      </div>
      <div className="decision-body">
        {item.kind !== 'park' && (
          <>
            <GateFacts gate={item.gate} at={at} />
            {item.gate.show !== null && <pre className="patch" aria-label="What the gate shows">{valueText(item.gate.show)}</pre>}
            {item.kind === 'question' && item.gate.question && (
              <div className="record-stack">
                <strong>Answer</strong>
                <span data-choices>{choices(item.gate)?.map(valueText).join(' · ') ?? valueText(item.gate.question.answer)}</span>
                {item.gate.question.default !== undefined && <small>Silence selects {valueText(item.gate.question.default)}</small>}
              </div>
            )}
            <Evidence gate={item.gate} />
          </>
        )}
        {item.kind === 'park' && (
          <div className="decision-facts">
            <span>Parked at {new Date(item.park.parked_at).toISOString().slice(0, 19).replace('T', ' ')} UTC</span>
            {item.park.scope && <span>Allowance {item.park.scope}</span>}
            <span className="mono-secondary">{item.park.id}</span>
          </div>
        )}
      </div>
    </section>
  );
}

function History({ gates }: { gates: Gate[] }) {
  return (
    <section className="console-panel" aria-label="Decision history">
      {gates.length === 0 && <p className="empty-state">Nothing has been decided yet.</p>}
      {gates.map((gate) => (
        <div className="line-item history-line" key={gate.id} data-resolved={gate.id}>
          <span className="record-stack"><strong>{gate.title}</strong><small className="mono-secondary">{gate.run} · {gate.step} · {gate.proposal}</small></span>
          <span className="mono-secondary">{resolutionText(gate.resolution)}</span>
        </div>
      ))}
    </section>
  );
}

export default function Decisions({ mode }: { mode: 'queue' | 'history' }) {
  const [loaded, setLoaded] = useState<Loaded>({ state: 'loading' });
  useEffect(() => {
    let live = true;
    const refresh = () => {
      load()
        .then((next) => { if (live) setLoaded(next); })
        .catch((e: unknown) => { if (live) setLoaded({ state: 'error', message: String(e) }); });
    };
    refresh();
    const timer = window.setInterval(refresh, POLL);
    return () => { live = false; window.clearInterval(timer); };
  }, []);

  if (loaded.state === 'loading') return <p className="console-panel empty-state" role="status">Reading the project's decisions…</p>;
  if (loaded.state === 'no-session') {
    return <p className="console-panel empty-state" role="alert">This tab holds no console session. Open the console with the link atomic printed on its terminal, or run <code>atomic</code> in this project from a terminal for a new one.</p>;
  }
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The decisions could not be read: {loaded.message}</p>;

  const view = decisionView(loaded.gates, loaded.parks);
  if (mode === 'history') return <History gates={view.history} />;
  const wanted = named();
  const selected = view.waiting.find((item) => item.id === wanted) ?? view.waiting[0];
  return (
    <div className="decision-workspace" data-subpage={wanted !== null || undefined}>
      <section className="console-panel decision-queue" aria-label="Waiting decisions">
        <div className="panel-bar"><h2>Waiting</h2><span className="panel-count">{view.waiting.length}</span></div>
        {view.waiting.map((item) => (
          <a className="decision-row record-link" key={item.id} href={itemHref(item.id)} data-waiting={item.id} aria-current={selected?.id === item.id ? 'page' : undefined}>
            <span className="record-stack"><strong>{item.title}</strong><small>{item.kind === 'park' ? 'Parked run' : item.kind === 'question' ? 'Question' : 'Approval'} · {item.run}</small></span>
            <span className="record-arrow" aria-hidden="true">›</span>
          </a>
        ))}
        {view.waiting.length === 0 && <p className="empty-state">All caught up.</p>}
      </section>
      {selected && <Detail item={selected} at={loaded.at} />}
    </div>
  );
}
