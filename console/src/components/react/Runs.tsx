// SPDX-License-Identifier: Apache-2.0
//
// The Overview and Runs screens on the project's own records, read from the
// console's API every few seconds: the runs, newest first; one run with its
// executions, its steps and what each step's calls used, its gates and its
// recorded turns; and, on the Overview, what waits for a person. Everything a
// run, a model or a command wrote is shown as text, never as markup.

import { useEffect, useState } from '/modules/vendor/react.js';
import type { Gate } from '../../lib/atomic.ts';
import { decisionView, resolutionText, valueText } from '../../lib/decision-view.ts';
import type { Park, Waiting as WaitingDecision } from '../../lib/decision-view.ts';
import { executionRows, runPath, startedText, statusTone, stepRows, usageText } from '../../lib/runs-view.ts';
import type { RunListed, RunShown } from '../../lib/runs-view.ts';
import { api } from '../../lib/session.ts';
import { timeline } from '../../lib/timeline.ts';
import type { RendererRun } from '../../lib/renderer-view.ts';
import RendererRunView from './RendererRun.tsx';

const POLL = 5000;

type Loaded<T> = { state: 'loading' } | { state: 'no-session' } | { state: 'error'; message: string } | { state: 'ready'; value: T };

function problem(status: number, body: unknown): string {
  const error = (body as { error?: { description?: unknown } } | null)?.error;
  return typeof error?.description === 'string' ? error.description : `the console answered ${status}`;
}

/** Ask the API for each of `paths`, and give their documents together. */
async function read(paths: string[]): Promise<Loaded<unknown[]>> {
  const answers = await Promise.all(paths.map((path) => api(path)));
  if (answers.some((a) => a.status === 401)) return { state: 'no-session' };
  const failed = answers.find((a) => a.status !== 200);
  if (failed) return { state: 'error', message: problem(failed.status, failed.body) };
  return { state: 'ready', value: answers.map((a) => a.body) };
}

function usePolled(paths: string[]): Loaded<unknown[]> {
  const [loaded, setLoaded] = useState<Loaded<unknown[]>>({ state: 'loading' });
  const key = paths.join(' ');
  useEffect(() => {
    let live = true;
    const refresh = () => {
      read(paths)
        .then((next) => { if (live) setLoaded(next); })
        .catch((e: unknown) => { if (live) setLoaded({ state: 'error', message: String(e) }); });
    };
    refresh();
    const timer = window.setInterval(refresh, POLL);
    return () => { live = false; window.clearInterval(timer); };
  }, [key]);
  return loaded;
}

function Pill({ status }: { status: string }) {
  return <span className="state-pill" data-tone={statusTone(status)}>{status}</span>;
}

function Waiting({ state }: { state: string }) {
  if (state === 'no-session') {
    return <p className="console-panel empty-state" role="alert">This tab holds no console session. Open the console with the link atomic printed on its terminal, or run <code>atomic</code> in this project from a terminal for a new one.</p>;
  }
  return <p className="console-panel empty-state" role="status">Reading the project's records…</p>;
}

function RunRows({ runs, limit }: { runs: RunListed[]; limit?: number }) {
  const shown = limit === undefined ? runs : runs.slice(0, limit);
  return (
    <>
      <div className="run-list-row list-labels" aria-hidden="true"><span>Workflow</span><span>Status</span><span>Started</span><span></span><span></span></div>
      {shown.map((run) => (
        <a className="run-list-row record-link" key={run.run} href={`/runs/?run=${encodeURIComponent(run.run)}`} data-run={run.run}>
          <span className="record-stack"><strong>{run.workflow}</strong><code>{run.run}</code></span>
          <span><Pill status={run.status} /></span>
          <span className="run-start mono-secondary">{startedText(run.started_at)}</span>
          <span></span>
          <span className="record-arrow" aria-hidden="true">›</span>
        </a>
      ))}
      {shown.length === 0 && <p className="empty-state">No runs yet.</p>}
    </>
  );
}

function RunDetail({ path }: { path: string }) {
  const loaded = usePolled([path]);
  if (loaded.state === 'loading' || loaded.state === 'no-session') return <Waiting state={loaded.state} />;
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The run could not be read: {loaded.message}</p>;
  const run = loaded.value[0] as RunShown | RendererRun;
  return 'renderer' in run ? <RendererRunView run={run} replay={false} /> : <RunDetailView run={run} />;
}

/** One run's page, from its `atomic runs show --json` document. */
export function RunDetailView({ run }: { run: RunShown }) {
  const gates = run.gates as Gate[];
  return (
    <div className="stack-12" data-run-detail={run.run}>
      <header className="screen-header">
        <div className="screen-heading">
          <a className="screen-parent" href="/runs/">Runs<span aria-hidden="true">/</span></a>
          <h1>{run.workflow}</h1>
          <span className="screen-context">{run.run}</span>
        </div>
        <div className="screen-actions">
          <a className="action-secondary" href={`/timeline/?run=${encodeURIComponent(run.run)}`}>Timeline</a>
          <Pill status={run.status} />
        </div>
      </header>
      {run.error && <div className="context-callout" data-tone="red"><span className="attention-icon" aria-hidden="true">!</span><div className="record-stack"><strong>The run failed</strong><code>{run.error}</code></div></div>}
      <div className="run-facts" aria-label="Run usage">
        <span><small>Usage</small><strong data-run-usage>{usageText(run.usage)}</strong></span>
        <span><small>Executions</small><strong>{run.attempts.length}</strong></span>
        <span><small>Layout</small><strong>{run.layout}</strong></span>
        {run.executor && <span><small>Executor</small><strong>{run.executor}</strong></span>}
      </div>
      <section className="console-panel" aria-label="Executions">
        <div className="panel-bar"><h2>Executions</h2><span className="panel-count">{run.attempts.length}</span></div>
        {executionRows(run).map((row) => (
          <div className="line-item history-line" key={row.attempt} data-execution={row.attempt}>
            <strong>Execution {row.attempt}</strong>
            <span className="mono-secondary">{row.started} · {row.said}</span>
          </div>
        ))}
      </section>
      <section className="console-panel run-steps" aria-label="Run steps">
        <div className="panel-bar"><h2>Steps</h2><span className="panel-count">{run.steps.length}</span></div>
        {stepRows(run).map((step) => (
          <div className="line-item history-line" key={step.position} data-step={step.position}>
            <span className="record-stack">
              <strong>{step.name}</strong>
              <small>{step.ran}{step.reused ? ' · reused from its checkpoint later' : ''} · {step.duration}</small>
              {step.error && <code className="error-text">{step.error}</code>}
            </span>
            <span className="mono-secondary" data-step-usage>{step.usage}</span>
          </div>
        ))}
      </section>
      {gates.length > 0 && (
        <section className="console-panel" aria-label="Gates">
          <div className="panel-bar"><h2>Gates</h2></div>
          {gates.map((gate) => (
            <a className="line-item history-line record-link" key={gate.id} href={gate.resolution === null ? `/decisions/?item=${encodeURIComponent(gate.id)}` : '/decisions/history/'}>
              <strong>{gate.title}</strong>
              <span className="mono-secondary">{resolutionText(gate.resolution)}</span>
            </a>
          ))}
        </section>
      )}
      <details className="disclosure">
        <summary><span>Input and output</span></summary>
        <div className="disclosure-body">
          <pre className="patch" aria-label="Input">{valueText(run.input)}</pre>
          {run.output !== null && <pre className="patch" aria-label="Output">{valueText(run.output)}</pre>}
        </div>
      </details>
      {run.threads.length > 0 && (
        <section className="console-panel" aria-label="Recorded turns">
          <div className="panel-bar"><h2>Recorded turns</h2></div>
          {run.threads.map((t) => (
            <div className="line-item history-line" key={t.step}><strong>{t.step}</strong><span className="mono-secondary">{t.kind ?? 'turn'} · {t.thread}</span></div>
          ))}
        </section>
      )}
    </div>
  );
}

function RunTimeline({ path }: { path: string }) {
  const loaded = usePolled([path]);
  if (loaded.state === 'loading' || loaded.state === 'no-session') return <Waiting state={loaded.state} />;
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The run could not be read: {loaded.message}</p>;
  const run = loaded.value[0] as RunShown | RendererRun;
  return 'renderer' in run ? <RendererRunView run={run} replay /> : <RunTimelineView run={run} now={Date.now()} />;
}

/** One run's timeline at `now`, from its `atomic runs show --json` document. */
export function RunTimelineView({ run, now }: { run: RunShown; now: number }) {
  const line = timeline(run, now);
  return (
    <div className="stack-12" data-timeline={run.run}>
      <header className="screen-header">
        <div className="screen-heading">
          <a className="screen-parent" href="/timeline/">Timeline<span aria-hidden="true">/</span></a>
          <h1>{run.workflow}</h1>
          <span className="screen-context">{run.run}</span>
        </div>
        <div className="screen-actions">
          <a className="action-secondary" href={`/runs/?run=${encodeURIComponent(run.run)}`}>Run</a>
          <Pill status={run.status} />
        </div>
      </header>
      <section className="console-panel" aria-label="Recovery points">
        <div className="panel-bar"><h2>Executions</h2><span className="panel-count">{line.recoveries.length}</span></div>
        {line.recoveries.map((r) => (
          <div className="line-item history-line" key={r.execution} data-recovery={r.execution}>
            <strong>{r.recovered ? 'Recovered' : 'Started'}</strong>
            <span className="mono-secondary">{startedText(r.at)} · {r.said}</span>
          </div>
        ))}
      </section>
      <section className="console-panel" aria-label="Step timeline">
        <div className="panel-bar"><h2>Steps</h2><span className="mono-secondary">{startedText(line.start)} to {startedText(line.end)}</span></div>
        <div className="waterfall trace-waterfall">
          <div className="span-row" aria-hidden="true">
            <span className="span-name">Executions</span>
            <span className="waterfall-track">
              {line.recoveries.map((r) => <span key={r.execution} className={`waterfall-bar ${r.place}`} data-kind={r.recovered ? 'gate' : 'chat'} />)}
            </span>
            <span className="span-time"></span>
          </div>
          {line.bars.map((bar, index) => (
            <div className="span-row" key={`${bar.label}-${index}`} data-bar={bar.label} data-execution={bar.execution ?? undefined} data-reused={bar.reused || undefined}>
              <span className={`span-name depth-${bar.kind === 'workflow' ? 0 : bar.kind === 'step' ? 1 : 2}`} data-kind={bar.failed ? 'error' : undefined} data-root={bar.kind === 'workflow' || undefined}>
                {bar.label}
                {bar.execution !== null && <small className="mono-secondary"> · execution {bar.execution}{bar.reused ? ', reused later' : ''}</small>}
              </span>
              <span role="img" aria-label={`${bar.label}: ${startedText(bar.start)}, ${bar.duration}`} className="waterfall-track">
                <span className={`waterfall-bar ${bar.place}`} data-kind={bar.failed ? 'error' : bar.kind === 'turn' ? 'chat' : undefined} />
              </span>
              <span className="span-time">{bar.duration}</span>
            </div>
          ))}
        </div>
      </section>
    </div>
  );
}

function TimelineList() {
  const loaded = usePolled(['/api/v0/runs']);
  if (loaded.state === 'loading' || loaded.state === 'no-session') return <Waiting state={loaded.state} />;
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The runs could not be read: {loaded.message}</p>;
  return <TimelineListView runs={loaded.value[0] as RunListed[]} />;
}

/** The runs to pick a timeline of. */
export function TimelineListView({ runs }: { runs: RunListed[] }) {
  return (
    <>
      <header className="screen-header"><div className="screen-heading"><h1>Timeline</h1></div></header>
      <section className="console-panel run-list" aria-label="Runs to see the timeline of">
        {runs.map((run) => (
          <a className="run-list-row record-link" key={run.run} href={`/timeline/?run=${encodeURIComponent(run.run)}`} data-run={run.run}>
            <span className="record-stack"><strong>{run.workflow}</strong><code>{run.run}</code></span>
            <span><Pill status={run.status} /></span>
            <span className="run-start mono-secondary">{startedText(run.started_at)}</span>
            <span></span>
            <span className="record-arrow" aria-hidden="true">›</span>
          </a>
        ))}
        {runs.length === 0 && <p className="empty-state">No runs yet.</p>}
      </section>
    </>
  );
}

function RunsList() {
  const loaded = usePolled(['/api/v0/runs']);
  if (loaded.state === 'loading' || loaded.state === 'no-session') return <Waiting state={loaded.state} />;
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The runs could not be read: {loaded.message}</p>;
  return <RunsListView runs={loaded.value[0] as RunListed[]} />;
}

/** The project's runs, the newest first. */
export function RunsListView({ runs }: { runs: RunListed[] }) {
  return (
    <>
      <header className="screen-header"><div className="screen-heading"><h1>Runs</h1></div></header>
      <section className="console-panel run-list" aria-label="Run records"><RunRows runs={runs} /></section>
    </>
  );
}

function Overview() {
  const loaded = usePolled(['/api/v0/gates', '/api/v0/parks', '/api/v0/runs?limit=10']);
  if (loaded.state === 'loading' || loaded.state === 'no-session') return <Waiting state={loaded.state} />;
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The project's records could not be read: {loaded.message}</p>;
  const [gates, parks, runs] = loaded.value as [Gate[], Park[], RunListed[]];
  return <OverviewView gates={gates} parks={parks} runs={runs} />;
}

const decisionGroups = [
  { kind: 'approval', title: 'Approvals', mark: '✓' },
  { kind: 'question', title: 'Questions', mark: '?' },
  { kind: 'park', title: 'Parked runs', mark: 'Ⅱ' },
] as const;

function DecisionCards({ waiting }: { waiting: WaitingDecision[] }) {
  return (
    <section className="overview-column" aria-labelledby="attention-title">
      <div className="overview-section-heading">
        <h2 id="attention-title">Needs you</h2>
        <a className="quiet-link" href="/decisions/">Open decision queue</a>
      </div>
      {decisionGroups.map(({ kind, title, mark }) => {
        const items = waiting.filter((item) => item.kind === kind);
        if (items.length === 0) return null;
        return (
          <section className="console-panel attention-panel" aria-label={title} key={kind}>
            <div className="panel-bar"><h2>{title}</h2><span className="panel-count">{items.length}</span></div>
            {items.map((item) => (
              <a className="attention-row record-link" key={item.id} href={`/decisions/?item=${encodeURIComponent(item.id)}`} data-waiting={item.id}>
                <span className="attention-icon" data-kind={kind} aria-hidden="true">{mark}</span>
                <span className="record-stack"><strong>{item.title}</strong><small>{item.run}</small></span>
                <span className="record-arrow" aria-hidden="true">›</span>
              </a>
            ))}
          </section>
        );
      })}
      {waiting.length === 0 && <p className="console-panel empty-state">No decisions are waiting.</p>}
    </section>
  );
}

function WaitingOn({ waiting }: { waiting: WaitingDecision[] }) {
  return (
    <section className="overview-column" aria-labelledby="waiting-title">
      <div className="overview-section-heading"><h2 id="waiting-title">What runs are waiting on</h2></div>
      <div className="waiting-board">
        {decisionGroups.map(({ kind, title }) => {
          const items = waiting.filter((item) => item.kind === kind);
          const runs = [...new Set(items.map((item) => item.run))];
          return (
            <section className="console-panel" aria-label={title} key={kind}>
              <div className="panel-bar"><h2>{title}</h2><strong className="waiting-total">{runs.length}</strong></div>
              {runs.length > 0 ? (
                <ul className="waiting-runs">
                  {runs.slice(0, 3).map((run) => <li key={run}><a className="quiet-link" href={`/runs/?run=${encodeURIComponent(run)}`}>{run}</a></li>)}
                  {runs.length > 3 && <li><a className="quiet-link" href="/decisions/">View all waiting decisions</a></li>}
                </ul>
              ) : <p className="empty-state">No runs waiting</p>}
            </section>
          );
        })}
      </div>
    </section>
  );
}

/** What waits for a person and the recent runs recorded by this project. */
export function OverviewView({ gates, parks, runs }: { gates: Gate[]; parks: Park[]; runs: RunListed[] }) {
  const waiting = decisionView(gates, parks).waiting;
  return (
    <div className="overview-workspace">
      <header className="screen-header overview-summary">
        <div className="screen-heading">
          <h1>{waiting.length === 0 ? 'You’re caught up' : `${waiting.length} decision${waiting.length === 1 ? '' : 's'} need${waiting.length === 1 ? 's' : ''} your attention`}</h1>
        </div>
      </header>
      <DecisionCards waiting={waiting} />
      <WaitingOn waiting={waiting} />
      <section className="console-panel run-list" aria-label="Recent runs">
        <div className="panel-bar"><h2>Recent runs</h2><a className="quiet-link" href="/runs/">All runs <span aria-hidden="true">↗</span></a></div>
        <RunRows runs={runs} />
      </section>
    </div>
  );
}

export default function Runs({ mode }: { mode: 'overview' | 'runs' | 'timeline' }) {
  if (mode === 'overview') return <Overview />;
  const id = new URLSearchParams(window.location.search).get('run');
  if (id === null) return mode === 'timeline' ? <TimelineList /> : <RunsList />;
  const path = runPath(id);
  if (path === null) return <p className="console-panel empty-state" role="alert">No run has that id. <a className="quiet-link" href="/runs/">See the runs</a>.</p>;
  return mode === 'timeline' ? <RunTimeline path={path} /> : <RunDetail path={path} />;
}
