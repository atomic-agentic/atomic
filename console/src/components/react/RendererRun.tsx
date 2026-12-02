// SPDX-License-Identifier: Apache-2.0

import { useState } from '/modules/vendor/react.js';
import { eventName, type RendererEvent, type RendererRun } from '../../lib/renderer-view.ts';
import { statusTone } from '../../lib/runs-view.ts';

function EventTitle({ event }: { event: RendererEvent }) {
  return <>{eventName[event.kind]}{event.scope ? ' · ' + event.scope : ''}</>;
}

function GateLink({ event }: { event: RendererEvent }) {
  if (!event.gate) return null;
  return event.gate.resolved ? (
    <a className="quiet-link" href="/decisions/history/">Decision history</a>
  ) : (
    <a className="quiet-link" href={`/decisions/?item=${encodeURIComponent(event.gate.id)}`}>Review decision</a>
  );
}

function EventFacts({ event }: { event: RendererEvent }) {
  return (
    <dl className="journal-facts">
      <div><dt>Sequence</dt><dd>{event.sequence}</dd></div>
      <div><dt>Claim epoch</dt><dd>{event.epoch}</dd></div>
      {event.status !== null && <div><dt>Status</dt><dd>{event.status}</dd></div>}
      {event.thread !== null && <div><dt>Thread</dt><dd><code>{event.thread}</code></dd></div>}
      {event.turn !== null && <div><dt>Turn</dt><dd><code>{event.turn}</code></dd></div>}
      {event.input_tokens !== null && <div><dt>Input tokens</dt><dd>{event.input_tokens.toLocaleString('en-US')}</dd></div>}
      {event.output_tokens !== null && <div><dt>Output tokens</dt><dd>{event.output_tokens.toLocaleString('en-US')}</dd></div>}
    </dl>
  );
}

function Replay({ journal }: { journal: RendererRun['renderer'] }) {
  const [selected, setSelected] = useState<number | null>(null);
  const { events, earlier_events } = journal;
  const found = events.findIndex((event) => event.sequence === selected);
  const index = found < 0 ? events.length - 1 : found;
  const event = events[index];
  return (
    <section className="console-panel journal-replay" aria-labelledby="journal-replay-title">
      <div className="panel-bar">
        <h2 id="journal-replay-title">Journal replay</h2>
        <span className="mono-secondary">Through #{journal.through}</span>
      </div>
      {event ? (
        <div className="panel-content stack-12">
          <label htmlFor="journal-position">Recorded event <strong>{index + 1} of {events.length}</strong></label>
          <input id="journal-position" className="journal-slider" type="range" min="0" max={events.length - 1} value={index}
            disabled={events.length === 1} aria-valuetext={`Sequence ${event.sequence}, ${eventName[event.kind]}`}
            onChange={(change) => setSelected(events[Number(change.currentTarget.value)].sequence)} />
          {earlier_events > 0 && <small>{earlier_events} earlier events omitted.</small>}
          <div className="journal-selected" aria-live="polite">
            <h3><EventTitle event={event} /></h3>
            <EventFacts event={event} />
            <GateLink event={event} />
          </div>
        </div>
      ) : <p className="empty-state">No displayable events have been committed.</p>}
    </section>
  );
}

function EventList({ title, events, omitted }: { title: string; events: RendererEvent[]; omitted: number }) {
  return (
    <section className="console-panel" aria-label={title}>
      <div className="panel-bar"><h2>{title}</h2></div>
      {omitted > 0 && <p className="empty-state">{omitted} earlier records omitted.</p>}
      {events.map((event) => (
        <div className="line-item history-line" key={event.sequence} data-journal-sequence={event.sequence}>
          <span className="record-stack">
            <strong><EventTitle event={event} /></strong>
            <small>#{event.sequence} · claim epoch {event.epoch}{event.status ? ' · ' + event.status : ''}</small>
          </span>
          <GateLink event={event} />
        </div>
      ))}
      {events.length === 0 && <p className="empty-state">No records here yet.</p>}
    </section>
  );
}

export default function RendererRunView({ run, replay }: { run: RendererRun; replay: boolean }) {
  const journal = run.renderer;
  const id = encodeURIComponent(run.run);
  return (
    <div className="stack-12">
      <header className="screen-header">
        <div className="screen-heading">
          <a className="screen-parent" href={replay ? '/timeline/' : '/runs/'}>{replay ? 'Timeline' : 'Runs'}<span aria-hidden="true">/</span></a>
          <h1>{run.workflow}</h1>
          <code className="screen-context">{run.run}</code>
        </div>
        <div className="screen-actions">
          <span className="state-pill" data-tone={statusTone(run.status)}>{run.status}</span>
          {journal.work_item !== null && <a className="action-secondary" href={`/graph/?item=${encodeURIComponent(journal.work_item)}`}>Work item</a>}
          <a className="action-secondary" href={replay ? `/runs/?run=${id}` : `/timeline/?run=${id}`}>{replay ? 'Run detail' : 'Journal replay'}</a>
        </div>
      </header>
      {replay ? <Replay journal={journal} /> : (
        <div className="journal-grid">
          <EventList title="What happened" events={journal.events} omitted={journal.earlier_events} />
          <div className="stack-12">
            <section className="console-panel" aria-label="Vital signs">
              <div className="panel-bar"><h2>Vital signs</h2></div>
              <dl className="panel-content journal-facts">
                <div><dt>Journal sequence</dt><dd>{journal.through}</dd></div>
                <div><dt>Claim changes</dt><dd>{journal.claim_changes}</dd></div>
                {journal.snapshot_through !== null && <div><dt>Checkpoint through</dt><dd>{journal.snapshot_through}</dd></div>}
              </dl>
            </section>
            {(journal.pending.length > 0 || journal.earlier_requests > 0) &&
              <EventList title="Requests without a recorded outcome" events={journal.pending} omitted={journal.earlier_requests} />}
          </div>
        </div>
      )}
    </div>
  );
}
