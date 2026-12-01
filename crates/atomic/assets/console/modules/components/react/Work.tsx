// SPDX-License-Identifier: Apache-2.0
//
// The Work graph and Goals screens on the project's own records, read from
// the console's API every few seconds. Everything an item, a handoff, a goal
// or its feedback says is shown as text, never as markup.

import { useEffect, useState } from '/modules/vendor/react.js';
import { api } from '../../lib/session.ts';
import { checksText, foundLink, goalCounts, goalName, holderText, itemCounts, kindOf, limitsText, measureText, SEARCH_STATES, searchPath } from '../../lib/work-view.ts';
import type { GoalBrief, GoalListed, GraphItem, ItemCriteria, ItemPolicy, ReadyItem, SearchHit } from '../../lib/work-view.ts';
import { runPath, startedText } from '../../lib/runs-view.ts';

const POLL = 5000;

type Loaded = { state: 'loading' } | { state: 'no-session' } | { state: 'error'; message: string } | { state: 'ready'; value: unknown[] };

function problem(status: number, body: unknown): string {
  const error = (body as { error?: { description?: unknown } } | null)?.error;
  return typeof error?.description === 'string' ? error.description : `the console answered ${status}`;
}

function usePolled(paths: (string | null)[]): Loaded {
  const [loaded, setLoaded] = useState<Loaded>({ state: 'loading' });
  const key = paths.join(' ');
  useEffect(() => {
    let live = true;
    const refresh = () => {
      Promise.all(paths.map((path) => (path === null ? Promise.resolve({ status: 200, body: null }) : api(path))))
        .then((answers) => {
          if (!live) return;
          if (answers.some((a) => a.status === 401)) return setLoaded({ state: 'no-session' });
          const failed = answers.find((a) => a.status !== 200);
          if (failed) return setLoaded({ state: 'error', message: problem(failed.status, failed.body) });
          setLoaded({ state: 'ready', value: answers.map((a) => a.body) });
        })
        .catch((e: unknown) => { if (live) setLoaded({ state: 'error', message: String(e) }); });
    };
    refresh();
    const timer = window.setInterval(refresh, POLL);
    return () => { live = false; window.clearInterval(timer); };
  }, [key]);
  return loaded;
}

function Blocked({ loaded, what }: { loaded: Loaded; what: string }) {
  if (loaded.state === 'no-session') {
    return <p className="console-panel empty-state" role="alert">This tab holds no console session. Open the console with the link atomic printed on its terminal, or run <code>atomic</code> in this project from a terminal for a new one.</p>;
  }
  if (loaded.state === 'error') return <p className="console-panel empty-state" role="alert">The {what} could not be read: {loaded.message}</p>;
  return <p className="console-panel empty-state" role="status">Reading the project's {what}…</p>;
}

function param(name: string): string | null {
  return new URLSearchParams(window.location.search).get(name);
}

/** An API path segment for `id`, or null for one the browser would fold away. */
function segment(id: string | null): string | null {
  if (id === null || id === '' || id === '.' || id === '..') return null;
  return encodeURIComponent(id);
}

function ItemDetail({ item, criteria, policy, rendererRuns }: { item: GraphItem; criteria: ItemCriteria; policy: ItemPolicy; rendererRuns: string[] }) {
  const counts = itemCounts(item);
  return (
    <section className="console-panel" aria-labelledby="item-title" data-item={item.id}>
      <div className="record-heading">
        <div className="decision-kicker">
          <span className="state-pill" data-tone={item.status === 'closed' ? 'green' : counts.blockers > 0 ? 'red' : 'blue'}>{item.status}</span>
          <span className="mono-secondary">{item.id} · {item.kind} · priority {item.priority} · {item.trust}</span>
        </div>
        <h2 id="item-title">{item.title}</h2>
        <span className="mono-secondary">{holderText(item)}{item.parent ? ` · under ${item.parent}` : ''}</span>
      </div>
      <div className="decision-body">
        {item.body && <pre className="patch" aria-label="Body">{item.body}</pre>}
        {item.acceptance_criteria && <div className="record-stack"><strong>Acceptance criteria</strong><pre className="patch">{item.acceptance_criteria}</pre></div>}
        {rendererRuns.length > 0 && <div className="record-stack">
          <strong>Renderer runs</strong>
          {rendererRuns.map((run) => runPath(run) !== null && <a className="quiet-link" key={run} href={`/runs/?run=${encodeURIComponent(run)}`}>{run}</a>)}
        </div>}
        <div className="record-stack" data-checks>
          <strong>Checks</strong>
          {checksText(criteria, policy).map((line) => <span key={line} className="mono-secondary">{line}</span>)}
          {criteria.criteria.length > 0 && <pre className="patch" aria-label="Criteria">{JSON.stringify(criteria.criteria, null, 2)}</pre>}
        </div>
        <div className="record-stack" data-blockers={counts.blockers}>
          <strong>Blocked by ({counts.blockers})</strong>
          {item.blocked_by.length === 0 ? <small>Nothing</small> : item.blocked_by.map((id) => <a key={id} className="quiet-link" href={`/graph/?item=${encodeURIComponent(id)}`}>{id}</a>)}
        </div>
        <div className="record-stack" data-edges={counts.edges}>
          <strong>Edges ({counts.edges})</strong>
          {item.edges.map((edge, i) => <span key={i} className="mono-secondary">{edge.kind} → <a className="quiet-link" href={`/graph/?item=${encodeURIComponent(edge.to)}`}>{edge.to}</a></span>)}
        </div>
        <div className="record-stack" data-handoffs={counts.handoffs}>
          <strong>Handoffs and notes ({counts.handoffs})</strong>
          {item.notes.map((note, i) => <div key={i} className="evidence-entry"><span>{note.author} · {note.trust}</span><pre className="patch">{note.text}</pre></div>)}
        </div>
      </div>
    </section>
  );
}

function Graph() {
  const item = segment(param('item'));
  const query = param('q');
  const state = param('status');
  const loaded = usePolled([
    '/api/v0/graph/ready',
    item === null ? null : `/api/v0/graph/items/${item}`,
    item === null ? null : `/api/v0/graph/items/${item}/criteria`,
    item === null ? null : `/api/v0/graph/items/${item}/policy`,
    searchPath(query, state),
    item === null ? null : `/api/v0/graph/items/${item}/renderer-runs`,
  ]);
  if (loaded.state !== 'ready') return <Blocked loaded={loaded} what="work graph" />;
  const [ready, shown, criteria, policy, found, rendererRuns] = loaded.value as [ReadyItem[], GraphItem | null, ItemCriteria | null, ItemPolicy | null, { results: SearchHit[] } | null, string[] | null];
  return <GraphView ready={ready} shown={shown} criteria={criteria} policy={policy} found={found} rendererRuns={rendererRuns ?? []} named={param('item')} subpage={item !== null} query={query} state={state} />;
}

interface GraphProps {
  ready: ReadyItem[];
  shown: GraphItem | null;
  criteria: ItemCriteria | null;
  policy: ItemPolicy | null;
  found: { results: SearchHit[] } | null;
  rendererRuns?: string[];
  /** The item the address names, as it names it. */
  named: string | null;
  /** Whether the address names an item the API can be asked for. */
  subpage: boolean;
  query: string | null;
  state: string | null;
}

/** The Work graph: what is ready, what a search found, and one item. */
export function GraphView({ ready, shown, criteria, policy, found, rendererRuns = [], named, subpage, query, state }: GraphProps) {
  return (
    <div className="decision-workspace" data-subpage={subpage || undefined}>
      <section className="console-panel decision-queue" aria-label="Ready items">
        <form className="action-form" action="/graph/" method="get" role="search">
          <label className="form-label" htmlFor="graph-search">Search titles, descriptions and handoffs</label>
          <input id="graph-search" className="console-input" name="q" defaultValue={query ?? ''} />
          <label className="form-label" htmlFor="graph-search-state">State</label>
          <select id="graph-search-state" className="console-input" name="status" defaultValue={state ?? ''}>
            {SEARCH_STATES.map((s) => <option key={s.value} value={s.value}>{s.label}</option>)}
          </select>
          <div className="actions"><button type="submit" className="action-secondary">Search</button></div>
        </form>
        {found && (
          <>
            <div className="panel-bar"><h2>Found</h2><span className="panel-count">{found.results.length}</span></div>
            {found.results.map((hit) => (
              <a className="decision-row record-link" key={hit.id} href={foundLink(hit.id, query, state)} aria-current={named === hit.id ? 'page' : undefined} data-found={hit.id}>
                <span className="record-stack"><strong>{hit.title}</strong><small>{hit.id} · {hit.status}</small><small data-excerpt>{hit.excerpt}</small></span>
                <span className="record-arrow" aria-hidden="true">›</span>
              </a>
            ))}
            {found.results.length === 0 && <p className="empty-state">Nothing matches{state ? ` in state ${state}` : ''}.</p>}
          </>
        )}
        <div className="panel-bar"><h2>Ready to claim</h2><span className="panel-count" data-ready={ready.length}>{ready.length}</span></div>
        {ready.map((r) => (
          <a className="decision-row record-link" key={r.id} href={`/graph/?item=${encodeURIComponent(r.id)}`} aria-current={named === r.id ? 'page' : undefined}>
            <span className="record-stack"><strong>{r.title}</strong><small>{r.id} · {kindOf(r)} · priority {r.priority} · {r.status}</small></span>
            <span className="record-arrow" aria-hidden="true">›</span>
          </a>
        ))}
        {ready.length === 0 && <p className="empty-state">Nothing is ready to claim.</p>}
      </section>
      {shown && criteria && policy ? <ItemDetail item={shown} criteria={criteria} policy={policy} rendererRuns={rendererRuns} /> : <p className="console-panel empty-state decision-detail">Pick an item to see its blockers, edges and handoffs.</p>}
    </div>
  );
}

function GoalDetail({ goal }: { goal: GoalBrief }) {
  const counts = goalCounts(goal);
  return (
    <section className="console-panel" aria-labelledby="goal-title" data-goal={goal.id}>
      <div className="record-heading">
        <div className="decision-kicker">
          <span className="state-pill" data-tone={goal.active ? 'green' : 'neutral'}>{goal.active ? 'active' : 'paused'}</span>
          <span className="mono-secondary">{goal.id} · revision {goal.revision}</span>
        </div>
        <h2 id="goal-title">{goal.definition.title}</h2>
        {goal.definition.description && <span className="card-description">{goal.definition.description}</span>}
      </div>
      <div className="decision-body">
        <div className="decision-facts"><span data-limits>{limitsText(goal)}</span><span data-measure>{measureText(goal)}</span></div>
        <div className="record-stack" data-wakes={counts.wakes}>
          <strong>Wakes ({counts.wakes}, {counts.acted} acted)</strong>
          {goal.wakes.map((w) => <span key={w.wake_id} className="mono-secondary">{startedText(w.happened_at)} · {w.outcome === 'act' ? 'acted' : 'no action'} · {w.spent_tokens} tokens · {w.reason}</span>)}
        </div>
        <div className="record-stack" data-children={counts.open + counts.closed}>
          <strong>Work items ({counts.open} open, {counts.closed} closed{goal.children_truncated ? `, of ${goal.total_children}` : ''})</strong>
          {[...goal.open_children, ...goal.closed_children].map((c) => <a key={c.id} className="quiet-link" href={`/graph/?item=${encodeURIComponent(c.id)}`}>{c.id} · {c.status}</a>)}
        </div>
        <div className="record-stack" data-feedback={counts.feedback}>
          <strong>Feedback ({counts.feedback})</strong>
          {goal.feedback.map((f, i) => <div key={i} className="evidence-entry"><span>{f.kind} · {f.principal} · {startedText(f.written_at)}</span><pre className="patch">{f.text}</pre></div>)}
        </div>
      </div>
    </section>
  );
}

function Goals() {
  const goal = segment(param('goal'));
  const loaded = usePolled(['/api/v0/goals', goal === null ? null : `/api/v0/goals/${goal}`]);
  if (loaded.state !== 'ready') return <Blocked loaded={loaded} what="goals" />;
  const [goals, shown] = loaded.value as [GoalListed[], GoalBrief | null];
  return <GoalsView goals={goals} shown={shown} chosen={param('goal')} subpage={goal !== null} />;
}

/** The goals, and one goal. */
export function GoalsView({ goals, shown, chosen, subpage }: { goals: GoalListed[]; shown: GoalBrief | null; chosen: string | null; subpage: boolean }) {
  return (
    <div className="decision-workspace" data-subpage={subpage || undefined}>
      <section className="console-panel decision-queue" aria-label="Goals">
        <div className="panel-bar"><h2>Goals</h2><span className="panel-count" data-goals={goals.length}>{goals.length}</span></div>
        {goals.map((g) => (
          <a className="decision-row record-link" key={g.id} href={`/goals/?goal=${encodeURIComponent(goalName(g.id))}`} aria-current={chosen === goalName(g.id) ? 'page' : undefined}>
            <span className="record-stack"><strong>{g.title}</strong><small>{g.id} · {g.active ? 'active' : 'paused'}</small></span>
            <span className="record-arrow" aria-hidden="true">›</span>
          </a>
        ))}
        {goals.length === 0 && <p className="empty-state">No goals yet: add one with <code>atomic goals add</code>.</p>}
      </section>
      {shown ? <GoalDetail goal={shown} /> : <p className="console-panel empty-state decision-detail">Pick a goal to see its limits, wakes, work items and feedback.</p>}
    </div>
  );
}

export default function Work({ mode }: { mode: 'graph' | 'goals' }) {
  return mode === 'graph' ? <Graph /> : <Goals />;
}
