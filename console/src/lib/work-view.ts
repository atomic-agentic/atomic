// SPDX-License-Identifier: Apache-2.0
//
// The Work graph and Goals screens' records, as the console's read API gives
// them: `GET /api/v0/graph/ready`, `/graph/items/<id>` and `/graph/search`,
// in the shapes `atomic graph ready|show|search --json` print, and
// `GET /api/v0/goals` and `/goals/<name>`, in the shapes `atomic goals
// list|show --json` print. Everything here is text the page shows as text.

import { clock } from './format.ts';

/** A ready item: an imported item keeps its own fields, a native one has atomic's. */
export interface ReadyItem {
  id: string;
  title: string;
  status: string;
  priority: number;
  issue_type?: string;
  kind?: string;
}

export interface GraphItem {
  id: string;
  title: string;
  body: string;
  kind: string;
  priority: number;
  status: string;
  parent: string | null;
  trust: string;
  created_by: string;
  acceptance_criteria: string | null;
  blocked_by: string[];
  edges: { kind: string; to: string }[];
  notes: { text: string; author: string; trust: string }[];
  holder: { claimant: string; epoch: number } | null;
}

/** A search result: its excerpt is plain text from the matched title, description or handoff. */
export interface SearchHit {
  id: string;
  title: string;
  status: string;
  excerpt: string;
}

/** The states the search box filters on, as `atomic graph search --status` names them; `''` is any. */
export const SEARCH_STATES: readonly { value: string; label: string }[] = [
  { value: '', label: 'Any state' },
  { value: 'open', label: 'Open only' },
  { value: 'in_progress', label: 'In progress' },
  { value: 'blocked', label: 'Blocked' },
  { value: 'deferred', label: 'Deferred' },
  { value: 'closed', label: 'Closed' },
  { value: 'pinned', label: 'Pinned' },
];

/**
 * The API search the box asks for, or null when it holds no phrase. Its
 * state goes to the API as given, so one the graph does not know is refused
 * there rather than dropped here.
 */
export function searchPath(query: string | null, state: string | null): string | null {
  if (query === null || query.trim() === '') return null;
  const asked = new URLSearchParams({ q: query });
  if (state !== null && state !== '') asked.set('status', state);
  return `/api/v0/graph/search?${asked.toString()}`;
}

/** Where a found item opens: the item by its canonical id, with the same search still shown. */
export function foundLink(id: string, query: string | null, state: string | null): string {
  const asked = new URLSearchParams({ item: id });
  if (query !== null && query.trim() !== '') {
    asked.set('q', query);
    if (state !== null && state !== '') asked.set('status', state);
  }
  return `/graph/?${asked.toString()}`;
}

export interface GoalListed {
  id: string;
  title: string;
  active: boolean;
}

export interface GoalBrief {
  id: string;
  definition: {
    title: string;
    description: string;
    measure: { kind: 'cel'; expr: string } | { kind: 'tools'; names: string[] } | null;
    budget: { period: 'day' | 'week'; tokens: number; runs: number };
    atoms: string[];
    toolsets: string[];
    approvers: string[];
    wake: unknown[];
  };
  active: boolean;
  revision: number;
  measure: { wake_id: string; sampled_at: number; value: unknown } | null;
  feedback: { kind: string; text: string; principal: string; written_at: number }[];
  ignores: unknown[];
  wakes: { wake_id: string; happened_at: number; outcome: 'act' | 'no_action'; reason: string; spent_tokens: number }[];
  open_children: { id: string; status: string }[];
  closed_children: { id: string; status: string }[];
  total_children: number;
  children_truncated: boolean;
  tokens_remaining: number;
  runs_remaining: number;
}

/** An item's kind, from either shape. */
export function kindOf(item: ReadyItem): string {
  return item.issue_type ?? item.kind ?? 'item';
}

/** The counts the Work graph screen shows of an item. */
export function itemCounts(item: GraphItem): { blockers: number; edges: number; handoffs: number } {
  return { blockers: item.blocked_by.length, edges: item.edges.length, handoffs: item.notes.length };
}

/** Who holds an item's lease, for a person. */
export function holderText(item: GraphItem): string {
  return item.holder === null ? 'Not claimed' : `Claimed by ${item.holder.claimant} (lease ${item.holder.epoch})`;
}

/** A goal's name, as `atomic goals show` takes it: its id without `goal-`. */
export function goalName(id: string): string {
  return id.startsWith('goal-') ? id.slice('goal-'.length) : id;
}

/** What a goal has left this period, for a person. */
export function limitsText(goal: GoalBrief): string {
  const { period, tokens, runs } = goal.definition.budget;
  return `${goal.tokens_remaining} of ${tokens} tokens and ${goal.runs_remaining} of ${runs} wakes left this ${period}`;
}

/** A goal's measure, for a person. */
export function measureText(goal: GoalBrief): string {
  const declared = goal.definition.measure;
  const how = declared === null ? 'no measure' : declared.kind === 'cel' ? `CEL ${declared.expr}` : `tools ${declared.names.join(', ')}`;
  if (goal.measure === null) return `${how}; not sampled yet`;
  return `${how}; last ${JSON.stringify(goal.measure.value)} at ${clock(goal.measure.sampled_at)} UTC`;
}

/** The counts and states the Goals screen shows of a goal. */
export function goalCounts(goal: GoalBrief): { wakes: number; acted: number; open: number; closed: number; feedback: number } {
  return {
    wakes: goal.wakes.length,
    acted: goal.wakes.filter((w) => w.outcome === 'act').length,
    open: goal.open_children.length,
    closed: goal.closed_children.length,
    feedback: goal.feedback.length,
  };
}

/** An item's structured criteria, as `atomic graph criteria show --json` prints them. */
export interface ItemCriteria {
  item_id: string;
  criteria: unknown[];
  set_by: string | null;
}

/** An item's close policy, as `atomic graph policy show --json` prints it. */
export interface ItemPolicy {
  item_id: string;
  policy: { requires: string[]; authorized_branch: string | null; source: string; set_by: string } | null;
}

/** What an item must have to close, for a person: its close policy and criteria. */
export function checksText(criteria: ItemCriteria, policy: ItemPolicy): string[] {
  const said: string[] = [];
  if (policy.policy === null) said.push('No close policy of its own');
  else {
    const branch = policy.policy.authorized_branch ? ` on ${policy.policy.authorized_branch}` : '';
    said.push(`Closes with ${policy.policy.requires.join(', ')}${branch} (${policy.policy.source}, set by ${policy.policy.set_by})`);
  }
  said.push(criteria.criteria.length === 0 ? 'No structured criteria' : `${criteria.criteria.length} structured criteria, set by ${criteria.set_by ?? 'unknown'}`);
  return said;
}
