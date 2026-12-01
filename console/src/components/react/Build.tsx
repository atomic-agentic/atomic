// SPDX-License-Identifier: Apache-2.0
//
// The Atoms and workflows, Evals and Configuration screens on the project's
// own definitions, kept eval reports and resolved settings, read from the
// console's API. Everything an author, a model or a setting wrote is shown as
// text, never as markup, and the configuration's values come masked from the
// API: the page holds no secret to show.

import { useState } from '/modules/vendor/react.js';
import { Blocked, usePolled } from './Polled.tsx';
import { permissionFacts, stepView } from '../../lib/definitions-view.ts';
import type { AtomDefinition, Definitions, WorkflowDefinition } from '../../lib/definitions-view.ts';
import { casesInOrder, latestByAtom, percent, provenanceText, rateText } from '../../lib/evals-view.ts';
import type { KeptReport, KeptReports } from '../../lib/evals-view.ts';
import { configPath, matching, sourceKind, valueText } from '../../lib/config-view.ts';
import type { Configuration } from '../../lib/config-view.ts';
import { startedText } from '../../lib/runs-view.ts';

/** Definitions, reports and settings change when someone edits a file or runs an eval. */
const POLL = 15000;

function param(name: string): string | null {
  return new URLSearchParams(window.location.search).get(name);
}

function link(page: string, key: string, value: string): string {
  return `/${page}/?${key}=${encodeURIComponent(value)}`;
}

function WorkflowDetail({ workflow }: { workflow: WorkflowDefinition }) {
  return (
    <section className="console-panel" aria-labelledby="definition-title" data-workflow={workflow.name}>
      <div className="record-heading">
        <div className="decision-kicker"><span className="state-pill">Workflow</span><span className="mono-secondary">version {workflow.version}</span></div>
        <h2 id="definition-title">{workflow.name}</h2>
        <code>{workflow.file}</code>
      </div>
      <ol className="definition-steps" aria-label="Workflow steps" data-steps={workflow.steps.length}>
        {workflow.steps.map((step) => {
          const view = stepView(step);
          return (
            <li className="line-item" key={step.id}>
              <span className="state-pill" data-tone={view.kind === 'Gate' ? 'amber' : 'neutral'}>{view.kind}</span>
              <span className="record-stack"><strong>{step.id}</strong><small>{view.detail}</small></span>
            </li>
          );
        })}
      </ol>
    </section>
  );
}

function AtomDetail({ atom }: { atom: AtomDefinition }) {
  return (
    <section className="console-panel" aria-labelledby="definition-title" data-atom={atom.name}>
      <div className="record-heading">
        <div className="decision-kicker"><span className="state-pill">{atom.kind}</span><span className="mono-secondary">version {atom.version}</span></div>
        <h2 id="definition-title">{atom.name}</h2>
        <code>{atom.file}</code>
        {atom.description && <p className="card-description">{atom.description}</p>}
      </div>
      <div className="panel-content stack-12">
        <dl className="compact-facts" data-permissions>
          {permissionFacts(atom).map(([label, value]) => <div key={label}><dt>{label}</dt><dd>{value}</dd></div>)}
        </dl>
        <dl className="compact-facts">
          <div><dt>Input schema</dt><dd><code>{atom.input}</code></dd></div>
          <div><dt>Output schema</dt><dd><code>{atom.output}</code></dd></div>
        </dl>
      </div>
    </section>
  );
}

function Atoms() {
  const loaded = usePolled(['/api/v0/definitions'], POLL);
  if (loaded.state !== 'ready') return <Blocked loaded={loaded} what="atoms and workflows" />;
  const [defs] = loaded.value as [Definitions];
  return <AtomsView defs={defs} atom={param('atom')} workflow={param('workflow')} />;
}

/** The project's workflows and atoms, and the one the address names. */
export function AtomsView({ defs, atom, workflow }: { defs: Definitions; atom: string | null; workflow: string | null }) {
  const shownWorkflow = workflow === null ? undefined : defs.workflows.find((w) => w.name === workflow);
  const shownAtom = atom === null ? undefined : defs.atoms.find((a) => a.name === atom);
  return (
    <div className="decision-workspace" data-subpage={atom !== null || workflow !== null || undefined}>
      <section className="console-panel decision-queue" aria-label="Definitions">
        <div className="panel-bar"><h2>Workflows</h2><span className="panel-count" data-workflows={defs.workflows.length}>{defs.workflows.length}</span></div>
        {defs.workflows.map((w) => (
          <a className="decision-row record-link" key={w.name} href={link('atoms', 'workflow', w.name)} aria-current={workflow === w.name ? 'page' : undefined}>
            <span className="record-stack"><strong>{w.name}</strong><small>{w.steps.length} steps</small></span>
            <span className="record-arrow" aria-hidden="true">›</span>
          </a>
        ))}
        {defs.workflows.length === 0 && <p className="empty-state">No workflows in this project.</p>}
        <div className="panel-bar"><h2>Atoms</h2><span className="panel-count" data-atoms={defs.atoms.length}>{defs.atoms.length}</span></div>
        {defs.atoms.map((a) => (
          <a className="decision-row record-link" key={a.name} href={link('atoms', 'atom', a.name)} aria-current={atom === a.name ? 'page' : undefined}>
            <span className="record-stack"><strong>{a.name}</strong><small>{a.kind}</small></span>
            <span className="record-arrow" aria-hidden="true">›</span>
          </a>
        ))}
        {defs.atoms.length === 0 && <p className="empty-state">No atoms in this project.</p>}
      </section>
      {shownWorkflow ? <WorkflowDetail workflow={shownWorkflow} />
        : shownAtom ? <AtomDetail atom={shownAtom} />
        : <p className="console-panel empty-state decision-detail">{atom !== null || workflow !== null ? 'The project has no definition of that name.' : "Pick a workflow to see its steps, or an atom to see its permissions."}</p>}
    </div>
  );
}

function ReportDetail({ kept, count }: { kept: KeptReport; count: number }) {
  const report = kept.report;
  return (
    <section className="console-panel" aria-labelledby="report-title" data-report={kept.id}>
      <div className="record-heading">
        <div className="decision-kicker">
          <h2 id="report-title">{kept.atom}</h2>
          <span className="state-pill" data-tone={kept.passed ? 'green' : 'red'}>{kept.passed ? 'Passed' : 'Failed'}</span>
        </div>
        <p className="card-description" data-rate>{rateText(kept)}</p>
        <span className="mono-secondary">{startedText(kept.at)} · {provenanceText(kept)} · {count} kept</span>
      </div>
      <div className="panel-content stack-12">
        {report.failures.length > 0 && (
          <div className="record-stack" data-failures={report.failures.length}>
            <strong>Why it failed</strong>
            {report.failures.map((f, i) => <span key={i} className="mono-secondary">{f}</span>)}
          </div>
        )}
        <h3 className="inspect-subheading">Cases <span className="panel-count">{report.cases.length}</span></h3>
        {casesInOrder(report).map((c) => (
          <details className="setting-disclosure" key={c.id} open={!c.passed} data-case={c.passed ? 'passed' : 'failed'}>
            <summary className="record-stack"><strong>{c.id}</strong><small>{c.passed ? 'passed' : `failed: ${c.failures.length} assertion(s) did not hold`}</small></summary>
            {c.failures.map((f, i) => <pre key={i} className="patch">{f}</pre>)}
            <pre className="patch" aria-label="Output">{c.output === null || c.output === undefined ? 'No output' : JSON.stringify(c.output, null, 2)}</pre>
          </details>
        ))}
      </div>
    </section>
  );
}

function Evals() {
  const loaded = usePolled(['/api/v0/evals'], POLL);
  if (loaded.state !== 'ready') return <Blocked loaded={loaded} what="eval reports" />;
  const [kept] = loaded.value as [KeptReports];
  return <EvalsView kept={kept} chosen={param('atom')} />;
}

/** Each atom's newest kept report, and the chosen atom's cases. */
export function EvalsView({ kept, chosen }: { kept: KeptReports; chosen: string | null }) {
  const atoms = latestByAtom(kept);
  const shown = chosen === null ? undefined : atoms.find((a) => a.latest.atom === chosen);
  return (
    <div className="decision-workspace" data-subpage={chosen !== null || undefined}>
      <section className="console-panel decision-queue" aria-label="Eval results by atom">
        <div className="panel-bar"><h2>Atoms</h2><span className="panel-count" data-evaluated={atoms.length}>{atoms.length}</span></div>
        {atoms.map(({ latest }) => (
          <a className="decision-row record-link" key={latest.atom} href={link('evals', 'atom', latest.atom)} aria-current={chosen === latest.atom ? 'page' : undefined}>
            <span className="record-stack"><strong>{latest.atom}</strong><small>{latest.passed ? 'Passed' : 'Failed'} · {provenanceText(latest)}</small></span>
            <span className="eval-compact-rate" data-state={latest.passed ? 'passed' : 'below threshold'}>{percent(latest.pass_rate)}%</span>
          </a>
        ))}
        {atoms.length === 0 && <p className="empty-state">No eval reports yet: run <code>atomic eval</code> in this project.</p>}
        {kept.unreadable.length > 0 && <p className="empty-state" role="alert" data-unreadable={kept.unreadable.length}>Not reports, in the project's eval directory: {kept.unreadable.join(', ')}</p>}
      </section>
      {shown ? <ReportDetail kept={shown.latest} count={shown.kept} /> : <p className="console-panel empty-state decision-detail">{chosen !== null ? 'No report of that atom is kept.' : "Pick an atom to see its newest report's cases."}</p>}
    </div>
  );
}

function Config() {
  const [profile, setProfile] = useState<string | null>(param('profile'));
  const [query, setQuery] = useState('');
  const loaded = usePolled([configPath(profile)], POLL);
  if (loaded.state !== 'ready') return <Blocked loaded={loaded} what="configuration" />;
  const [config] = loaded.value as [Configuration];
  const choose = (value: string) => {
    const next = value === '' ? null : value;
    setProfile(next);
    // The choice is the page's: only the address changes, and nothing runs.
    window.history.replaceState(null, '', next === null ? '/config/' : link('config', 'profile', next));
  };
  return <ConfigView config={config} profile={profile} query={query} choose={choose} search={setQuery} />;
}

interface ConfigProps {
  config: Configuration;
  /** The profile picked, or null for the process's own. */
  profile: string | null;
  query: string;
  choose: (profile: string) => void;
  search: (query: string) => void;
}

/** The resolved settings of the picked profile, those matching `query`. */
export function ConfigView({ config, profile, query, choose, search }: ConfigProps) {
  const shown = matching(config.settings, query);
  return (
    <>
      <div className="settings-tools">
        <label className="profile-label">
          Profile
          <select className="profile-select" value={profile ?? ''} onChange={(event) => choose(event.target.value)} data-profiles={config.profiles.length}>
            <option value="">this process’s own</option>
            {config.profiles.map((name) => <option key={name} value={name}>{name}</option>)}
          </select>
        </label>
      </div>
      <section className="console-panel" aria-labelledby="settings-title">
        <div className="panel-bar settings-tools">
          <h2 id="settings-title">Resolved settings</h2>
          <label className="setting-search"><span className="visually-hidden">Search settings</span><input type="search" className="console-input" placeholder="Search settings" value={query} onChange={(event) => search(event.target.value)} /></label>
        </div>
        <div className="setting-main list-labels" aria-hidden="true"><span>Setting</span><span>Value</span><span>Source</span><span></span></div>
        {shown.map((s) => (
          <div className="setting-main" key={s.setting} data-setting={s.setting}>
            <span className="setting-key">{s.setting}</span>
            <span className="setting-value">{valueText(s.value)}</span>
            <span className="setting-source"><span className="source-dot" data-source={sourceKind(s.source)} aria-hidden="true"></span>{s.source}</span>
            <span></span>
          </div>
        ))}
        {shown.length === 0 && <p className="empty-state" role="status">No matching settings.</p>}
      </section>
      {config.notes.length > 0 && (
        <section className="console-panel" aria-label="Notes">
          <div className="panel-bar"><h2>Notes</h2><span className="panel-count">{config.notes.length}</span></div>
          <div className="panel-content stack-12">{config.notes.map((n, i) => <span key={i} className="mono-secondary">{n}</span>)}</div>
        </section>
      )}
      <p className="mono-secondary">{config.project}</p>
    </>
  );
}

export default function Build({ mode }: { mode: 'atoms' | 'evals' | 'config' }) {
  return mode === 'atoms' ? <Atoms /> : mode === 'evals' ? <Evals /> : <Config />;
}
