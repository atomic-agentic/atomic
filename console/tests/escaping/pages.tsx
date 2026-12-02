// SPDX-License-Identifier: Apache-2.0
//
// Every console view rendered from the fixture records.

import type { ReactElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import type { Gate } from '../../src/lib/atomic.ts';
import { decisionView } from '../../src/lib/decision-view.ts';
import type { Park } from '../../src/lib/decision-view.ts';
import type { RunListed, RunShown } from '../../src/lib/runs-view.ts';
import type { Definitions } from '../../src/lib/definitions-view.ts';
import type { KeptReports } from '../../src/lib/evals-view.ts';
import type { Configuration } from '../../src/lib/config-view.ts';
import type { GoalBrief, GoalListed, GraphItem, ItemCriteria, ItemPolicy, ReadyItem, SearchHit } from '../../src/lib/work-view.ts';
import { GoalsView, GraphView } from '../../src/components/react/Work.tsx';
import { OverviewView, RunDetailView, RunsListView, RunTimelineView, TimelineListView } from '../../src/components/react/Runs.tsx';
import RendererRunView from '../../src/components/react/RendererRun.tsx';
import type { RendererRun } from '../../src/lib/renderer-view.ts';
import { Detail, History, WaitingList } from '../../src/components/react/Decisions.tsx';
import { AtomsView, ConfigView, EvalsView } from '../../src/components/react/Build.tsx';
import { Blocked } from '../../src/components/react/Polled.tsx';

export interface Records {
  decisions: { gates: Gate[]; parks: Park[] };
  run: RunShown;
  rendererRun: RendererRun;
  runs: RunListed[];
  graph: { ready: ReadyItem[]; item: GraphItem; search: { results: SearchHit[] }; criteria: ItemCriteria; policy: ItemPolicy; rendererRuns: string[] };
  goals: { goals: GoalListed[]; brief: GoalBrief };
  definitions: Definitions;
  evals: KeptReports;
  config: Configuration;
  /** An error the API answered with. */
  error: string;
}

/** Each screen's HTML, by the screen and what it shows. */
export function pages(r: Records): [string, string][] {
  const view = decisionView(r.decisions.gates, r.decisions.parks);
  const none = () => {};
  const out: [string, ReactElement][] = [
    ['overview', <OverviewView gates={r.decisions.gates} parks={r.decisions.parks} runs={r.runs} />],
    ['runs', <RunsListView runs={r.runs} />],
    ['run', <RunDetailView run={r.run} />],
    ['renderer run', <RendererRunView run={r.rendererRun} replay={false} />],
    ['renderer replay', <RendererRunView run={r.rendererRun} replay />],
    ['timeline list', <TimelineListView runs={r.runs} />],
    ['timeline', <RunTimelineView run={r.run} now={Date.now()} />],
    ['decision queue', <WaitingList waiting={view.waiting} selected={view.waiting[0]?.id ?? null} />],
    ['decision history', <History gates={view.history} />],
    ['work graph', <GraphView ready={r.graph.ready} shown={r.graph.item} criteria={r.graph.criteria} policy={r.graph.policy} rendererRuns={r.graph.rendererRuns} found={r.graph.search} named={r.graph.item.id} subpage query={r.graph.item.title} state={null} />],
    ['work graph, nothing found', <GraphView ready={r.graph.ready} shown={null} criteria={null} policy={null} found={{ results: [] }} named={null} subpage={false} query={r.graph.item.title} state="open" />],
    ['goals', <GoalsView goals={r.goals.goals} shown={r.goals.brief} chosen={r.goals.goals[0]?.id ?? null} subpage />],
    ['error', <Blocked loaded={{ state: 'error', message: r.error }} what="records" />],
  ];
  for (const item of view.waiting) {
    for (const available of [true, false]) {
      out.push([`decision ${item.kind} ${available ? 'decidable' : 'not decidable'}`, <Detail item={item} at={Date.now()} deciding={{ csrf: r.error, available, reason: available ? null : r.error }} done={none} />]);
    }
  }
  for (const w of r.definitions.workflows) out.push([`workflow ${w.name}`, <AtomsView defs={r.definitions} atom={null} workflow={w.name} />]);
  for (const a of r.definitions.atoms) out.push([`atom ${a.name}`, <AtomsView defs={r.definitions} atom={a.name} workflow={null} />]);
  for (const k of r.evals.reports) out.push([`evals ${k.atom}`, <EvalsView kept={r.evals} chosen={k.atom} />]);
  out.push(['configuration', <ConfigView config={r.config} profile={r.config.profiles[0] ?? null} query="" choose={none} search={none} />]);
  return out.map(([name, element]) => [name, renderToStaticMarkup(element)]);
}
