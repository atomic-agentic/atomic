// SPDX-License-Identifier: Apache-2.0
//
// The Decisions screen on the project's own records: what waits for a
// person (open gates and questions, then parked runs) and what was resolved,
// read from the console's API every few seconds. Everything a run, a model
// or a command wrote is shown as text, never as markup.

import { useEffect, useRef, useState } from '/modules/vendor/react.js';
import type { Gate } from '../../lib/atomic.ts';
import { choices, deadlineText, decisionView, resolutionText, shown, valueText } from '../../lib/decision-view.ts';
import type { Park, Waiting } from '../../lib/decision-view.ts';
import { api } from '../../lib/session.ts';

/** How often the screen asks again, in milliseconds. */
const POLL = 5000;

/** Whether this console can decide, and if not why, as its session says. */
export interface Deciding {
  csrf: string;
  available: boolean;
  reason: string | null;
}

type Loaded =
  | { state: 'loading' }
  | { state: 'no-session' }
  | { state: 'error'; message: string }
  | { state: 'ready'; gates: Gate[]; parks: Park[]; at: number; deciding: Deciding };

/** The message of an API error document, or a status. */
function problem(status: number, body: unknown): string {
  const error = (body as { error?: { description?: unknown } } | null)?.error;
  return typeof error?.description === 'string' ? error.description : `the console answered ${status}`;
}

async function load(): Promise<Loaded> {
  const [gates, parks, session] = await Promise.all([
    api('/api/v0/gates?all=true'),
    api('/api/v0/parks'),
    api('/api/v0/session'),
  ]);
  if (gates.status === 401 || parks.status === 401 || session.status === 401) return { state: 'no-session' };
  if (session.status !== 200) return { state: 'error', message: problem(session.status, session.body) };
  const said = session.body as { csrf?: unknown; decisions?: { available?: unknown; reason?: unknown } };
  if (typeof said.csrf !== 'string') return { state: 'error', message: 'the console gave no session token' };
  const deciding: Deciding = {
    csrf: said.csrf,
    available: said.decisions?.available === true,
    reason: typeof said.decisions?.reason === 'string' ? said.decisions.reason : null,
  };
  if (gates.status !== 200) return { state: 'error', message: problem(gates.status, gates.body) };
  if (parks.status !== 200) return { state: 'error', message: problem(parks.status, parks.body) };
  if (!Array.isArray(gates.body) || !Array.isArray(parks.body)) {
    return { state: 'error', message: 'the console answered something that is not a list' };
  }
  return { state: 'ready', gates: gates.body as Gate[], parks: parks.body as Park[], at: Date.now(), deciding };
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

/** A new command id: one per decision the person means, kept for its retries. */
function newCommand(): string {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return 'console-' + [...bytes].map((b) => b.toString(16).padStart(2, '0')).join('');
}

/** The path a decision on `item` is sent to. */
function decisionPath(item: Waiting, action: 'approve' | 'reject' | 'answer' | 'release'): string {
  const base = item.kind === 'park' ? 'parks' : 'gates';
  return `/api/v0/${base}/${encodeURIComponent(item.id)}/${action}`;
}

interface ActionsProps {
  item: Waiting;
  deciding: Deciding;
  done: () => void;
}

/**
 * The controls that decide `item`, through the console's API with the
 * tab's session: disabled, with the reason, where the console cannot decide.
 * One command id stands for one decision, so sending it again, after a
 * failure to hear the answer, decides nothing twice.
 */
function Actions({ item, deciding, done }: ActionsProps) {
  const [comment, setComment] = useState('');
  const [answer, setAnswer] = useState<string>('');
  const [tokens, setTokens] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const command = useRef<{ key: string; id: string } | null>(null);
  const options = item.kind === 'question' ? choices(item.gate) : null;

  async function send(action: 'approve' | 'reject' | 'answer' | 'release', body: Record<string, unknown>) {
    const key = JSON.stringify([item.id, action, body]);
    if (command.current?.key !== key) command.current = { key, id: newCommand() };
    setBusy(true);
    setError('');
    try {
      const sent = await api(decisionPath(item, action), { body: { ...body, command_id: command.current.id }, csrf: deciding.csrf });
      if (sent.status === 200) {
        command.current = null;
        done();
      } else {
        setError(problem(sent.status, sent.body));
      }
    } catch (e) {
      setError(`the decision may not have been sent: ${String(e)}; sending it again decides it once`);
    } finally {
      setBusy(false);
    }
  }

  if (!deciding.available) {
    return (
      <div className="decision-controls" data-decisions-unavailable>
        <p className="footnote" role="note">This console cannot decide here: {deciding.reason ?? 'no reason was given'}.</p>
        <div className="actions"><button type="button" className="action-primary" disabled>Decide</button></div>
      </div>
    );
  }
  const commented = comment.trim() === '' ? {} : { comment: comment.trim() };
  if (item.kind === 'park') {
    return (
      <form className="action-form" onSubmit={(event) => {
        event.preventDefault();
        if (tokens.trim() === '') { void send('release', { ...commented }); return; }
        const limit = Number(tokens);
        if (!Number.isSafeInteger(limit) || limit < 0) { setError('Enter a whole number of tokens, or leave it empty.'); return; }
        void send('release', { ...commented, tokens: limit });
      }}>
        <label className="form-label" htmlFor="token-cap">Raise the token cap to (optional)</label>
        <input id="token-cap" className="console-input" inputMode="numeric" value={tokens} onChange={(event) => setTokens(event.target.value)} />
        <label htmlFor="park-comment" className="form-label">Comment</label>
        <textarea id="park-comment" className="comment-field" rows={1} value={comment} onChange={(event) => setComment(event.target.value)} />
        {error && <p className="form-error" role="alert">{error}</p>}
        <div className="actions"><button type="submit" className="action-primary" disabled={busy}>Release</button></div>
      </form>
    );
  }
  const proposal = item.gate.proposal;
  if (item.kind === 'question') {
    return (
      <form className="action-form" onSubmit={(event) => {
        event.preventDefault();
        let value: unknown = answer;
        if (options === null) {
          try { value = JSON.parse(answer); } catch { value = answer; }
        } else if (answer === '') { setError('Choose an answer.'); return; }
        else value = options[Number(answer)];
        void send('answer', { ...commented, proposal, answer: value });
      }}>
        {options !== null ? (
          <fieldset className="choices">
            <legend className="form-label">Answer</legend>
            {options.map((choice, index) => (
              <label key={index} className={answer === String(index) ? 'selected-choice' : 'choice'}>
                <input type="radio" name="answer" className="accent-input" value={index} checked={answer === String(index)} onChange={() => setAnswer(String(index))} />
                {valueText(choice)}
              </label>
            ))}
          </fieldset>
        ) : (
          <>
            <label className="form-label" htmlFor="answer">Answer (JSON, or text)</label>
            <textarea id="answer" className="comment-field" rows={2} value={answer} onChange={(event) => setAnswer(event.target.value)} />
          </>
        )}
        {error && <p className="form-error" role="alert">{error}</p>}
        <div className="actions"><button type="submit" className="action-primary" disabled={busy}>Send answer</button></div>
      </form>
    );
  }
  return (
    <div className="decision-controls">
      <label htmlFor="gate-comment" className="form-label">Comment</label>
      <textarea id="gate-comment" className="comment-field" rows={1} value={comment} onChange={(event) => setComment(event.target.value)} />
      {error && <p className="form-error" role="alert">{error}</p>}
      <div className="actions">
        <button type="button" className="action-primary" disabled={busy} onClick={() => void send('approve', { ...commented, proposal })}>Approve</button>
        <button type="button" className="action-secondary" disabled={busy} onClick={() => void send('reject', { ...commented, proposal })}>Reject</button>
      </div>
    </div>
  );
}

/** One waiting decision, with the controls that decide it. */
export function Detail({ item, at, deciding, done }: { item: Waiting; at: number; deciding: Deciding; done: () => void }) {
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
      <Actions key={item.id} item={item} deciding={deciding} done={done} />
    </section>
  );
}

/** The resolved gates, the newest first. */
export function History({ gates }: { gates: Gate[] }) {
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

/** What waits for a person, `selected` marked. */
export function WaitingList({ waiting, selected }: { waiting: Waiting[]; selected: string | null }) {
  return (
    <section className="console-panel decision-queue" aria-label="Waiting decisions">
      <div className="panel-bar"><h2>Waiting</h2><span className="panel-count">{waiting.length}</span></div>
      {waiting.map((item) => (
        <a className="decision-row record-link" key={item.id} href={itemHref(item.id)} data-waiting={item.id} aria-current={selected === item.id ? 'page' : undefined}>
          <span className="record-stack"><strong>{item.title}</strong><small>{item.kind === 'park' ? 'Parked run' : item.kind === 'question' ? 'Question' : 'Approval'} · {item.run}</small></span>
          <span className="record-arrow" aria-hidden="true">›</span>
        </a>
      ))}
      {waiting.length === 0 && <p className="empty-state">All caught up.</p>}
    </section>
  );
}

export default function Decisions({ mode }: { mode: 'queue' | 'history' }) {
  const [loaded, setLoaded] = useState<Loaded>({ state: 'loading' });
  const [asked, setAsked] = useState(0);
  // The item the panel first showed with no `?item=`, kept by its id: only
  // the person's own pick moves the panel.
  const pinned = useRef<string | null>(null);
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
  }, [asked]);

  if (loaded.state === 'loading') return <p className="console-panel empty-state" role="status">Reading the project's decisions…</p>;
  if (loaded.state === 'no-session') {
    return <p className="console-panel empty-state" role="alert">This tab holds no console session. Open the console with the link atomic printed on its terminal, or run <code>atomic</code> in this project from a terminal for a new one.</p>;
  }
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The decisions could not be read: {loaded.message}</p>;

  const view = decisionView(loaded.gates, loaded.parks);
  if (mode === 'history') return <History gates={view.history} />;
  const wanted = named();
  const panel = shown(view, wanted, pinned.current);
  if (wanted === null && pinned.current === null && panel.state === 'item') pinned.current = panel.item.id;
  const selected = panel.state === 'item' ? panel.item : null;
  return (
    <div className="decision-workspace" data-subpage={wanted !== null || undefined}>
      <WaitingList waiting={view.waiting} selected={selected?.id ?? null} />
      {selected && <Detail item={selected} at={loaded.at} deciding={loaded.deciding} done={() => setAsked((n) => n + 1)} />}
      {panel.state === 'gone' && (
        <section className="console-panel decision-detail" role="status" data-gone={panel.id}>
          <p className="empty-state">This decision is no longer waiting: it was decided, here or elsewhere, or it expired. Nothing here decides another in its place. <a className="quiet-link" href="/decisions/history/">See the history</a> or pick one from the queue.</p>
        </section>
      )}
    </div>
  );
}
